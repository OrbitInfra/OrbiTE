//! CQE identity checks and dispatch to the exact grant sharing a physical QP.

use super::*;

impl ProgressState {
    pub(super) fn complete(&self, completion: sys::Completion, receive_cq: bool, now: Instant) {
        let Ok((tag, slot)) =
            orbit_rdma::provider::WorkNamespaces::decode(super::super::WR_ID_STRIDE, completion.id)
        else {
            self.fail(Fault::Protocol("RDMA completion identity"));
            return;
        };
        if slot == 0 {
            self.fail(Fault::Protocol("RDMA completion identity"));
            return;
        }
        // Never hold the store lock while locking a grant or physical QP.
        // Finished grant records may disappear while their donated RQ slot lives.
        if receive_cq {
            let mut records = Vec::new();
            self.control
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .qps
                .snapshot(&mut records);
            let result = self.complete_receive(&records, completion);
            if let Err(error) = result {
                self.fail(Fault::from_error(error));
            }
            self.quota.released();
            return;
        }
        let (record, lane_fault) = {
            let control = self.control.lock().unwrap_or_else(|p| p.into_inner());
            (control.qps.work_owner(tag, false), control.fault)
        };
        let Some(record) = record else {
            self.fail(Fault::Protocol("RDMA unknown completion owner"));
            return;
        };
        let mut request = record.state.lock().unwrap_or_else(|p| p.into_inner());
        let mut result = if completion.qpn != request.qpn {
            Err(Error::Protocol("RDMA completion QP identity"))
        } else if let Some(work) = &mut request.work {
            work.queue.complete(completion, work.operation, now)
        } else {
            Err(Error::Protocol("RDMA completion before submission"))
        };
        if result.is_ok() && !receive_cq {
            let operation = request.work.as_ref().map(|w| w.operation);
            if request.work.as_ref().is_some_and(|w| w.queue.finished()) {
                request.phase = Phase::Connected;
            }
            if matches!(
                operation,
                Some(slice::Operation::Bind | slice::Operation::Invalidate)
            ) {
                if let Some(grant) = request.resources.as_mut().and_then(|r| r.grant.as_mut()) {
                    if let Some(window) = &mut grant.handles.host_window {
                        result = window
                            .complete(
                                completion.qpn,
                                completion.id,
                                completion.status,
                                completion.opcode,
                            )
                            .map_err(|_| Error::Protocol("RDMA host window completion"));
                    } else {
                        grant.window_bound = operation == Some(slice::Operation::Bind);
                    }
                }
            }
        }
        if let Err(error) = result {
            let fault = Fault::from_error(error);
            // A later CQE in the same poll can retire its WR after a lane fault.
            // Keep the logical cause already observed by this grant.
            request
                .failure
                .get_or_insert_with(|| lane_fault.map_or(fault, Fault::for_lane_retirement));
            drop(request);
            self.fail(fault);
        } else {
            if request
                .work
                .as_ref()
                .is_some_and(|work| work.queue.finished())
            {
                record.actions.fetch_and(!WORK, Ordering::Release);
            }
            drop(request);
        }
        self.quota.released();
        // The handler owns a strong record until all of its accesses have ended.
        record.changed.notify_all();
    }

    fn complete_receive(&self, records: &[Arc<Record>], completion: sys::Completion) -> Result<()> {
        let donor = records
            .iter()
            .find(|record| {
                record
                    .connection
                    .retiring()
                    .receive_queue
                    .owns(completion.id)
            })
            .ok_or(Error::Protocol("RDMA unknown receive owner"))?;
        let receipt = {
            let mut connection = donor.connection.lock()?;
            if completion.qpn != connection.local.qpn {
                return Err(Error::Protocol("RDMA completion QP identity"));
            }
            connection.receive_queue.complete(completion)?
        };
        for record in records {
            if !Arc::ptr_eq(&record.connection, &donor.connection) {
                continue;
            }
            let mut request = record.lock()?;
            if !request
                .receive
                .as_ref()
                .is_some_and(|work| Arc::ptr_eq(work, &receipt))
            {
                continue;
            }
            let grant = request
                .resources
                .as_mut()
                .ok_or(Error::Internal("missing RDMA receive owner"))?
                .grant_mut()?;
            if (!grant.bound() && !grant.handles.remote_mr) || grant.rkey != receipt.rkey {
                return Err(Error::Protocol("RDMA receive changed grant authority"));
            }
            let host_window = grant.handles.host_window.is_some();
            if host_window
                != (receipt.expected[COMPLETION_MESSAGE_SIZE - 1]
                    == super::super::protocol::HOST_WINDOW)
            {
                return Err(Error::Protocol(
                    "RDMA receive changed window revocation mode",
                ));
            }
            // Plain SEND acknowledges peer use. Only the owner's LOCAL_INV can retire a host window.
            if !host_window {
                grant.window_bound = false;
            }
            receipt.mark_completed();
            let mut usage = self.usage.lock().unwrap_or_else(|p| p.into_inner());
            usage.completed_receives += 1;
            if grant.handles.gpu_parent {
                usage.invalidated_gpu_grant_keys += 1;
            } else {
                usage.completed_window_invalidations +=
                    u64::from(!host_window && !grant.handles.remote_mr);
            }
            drop(usage);
            drop(request);
            record.changed.notify_all();
            return Ok(());
        }
        Err(Error::Protocol("RDMA receive grant owner mismatch"))
    }
}
