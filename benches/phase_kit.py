"""Diagnostic archive only. Instrument one pristine 7dc2fa1 tracing clone per build."""
from pathlib import Path


MARKER = r'''
use std::sync::{LazyLock, Mutex};

type Event = (&'static str, u64, u64, i32, i32);
const MAX_EVENTS: usize = 32768;
static EVENTS: LazyLock<Mutex<Vec<Event>>> =
    LazyLock::new(|| Mutex::new(Vec::with_capacity(MAX_EVENTS)));

thread_local! {
    #[allow(unsafe_code)]
    static TID: i32 = {
        // SAFETY: gettid returns the calling thread's Linux TID without pointer arguments.
        unsafe { libc::gettid() }
    };
}

#[allow(unsafe_code)]
pub(super) fn mark(name: &'static str, tag: u64, value: i32) {
    let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: CLOCK_MONOTONIC writes one timespec into live process memory.
    assert_eq!(unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut t) }, 0);
    let ns = t.tv_sec as u64 * 1_000_000_000 + t.tv_nsec as u64;
    let mut events = EVENTS.lock().unwrap();
    assert!(events.len() < MAX_EVENTS, "incomplete diagnostic: READ_WALL event cap");
    events.push((name, ns, tag, value, TID.with(|tid| *tid)));
}

pub(super) fn flush() {
    for (name, ns, tag, value, tid) in EVENTS.lock().unwrap().drain(..) {
        eprintln!("READ_WALL {name} {ns} {tag} {value} {tid}");
    }
}
'''


def instrument(src: Path):
    """Emit CLOCK_MONOTONIC READ_WALL rows on close. Never apply to the acceptance binary."""
    directory = Path(src) / 'src/transport/io_uring'
    edits = {}

    def replace(file, old, new):
        path = directory / file
        s = edits[path] if path in edits else path.read_text()
        if s.count(old) != 1:
            raise ValueError(f'{file}: expected one occurrence of {old!r}, got {s.count(old)}')
        edits[path] = s.replace(old, new)

    def before(file, s, line):
        replace(file, s, line + '\n' + s)

    def after(file, s, line):
        replace(file, s, s + '\n' + line)

    after('mod.rs', 'mod ring;', 'mod wall;')
    after('mod.rs','pub(crate) fn close(&self) -> Result<()> {','        wall::flush();')
    before('mod.rs','        let count = progress.map_or(requests.len(), |(p, first)| {',
           '        wall::mark("execute", requests.len() as u64, requests[0].length as i32);')
    before('mod.rs','    if !task.complete(operation, result, Instant::now() >= deadline) {',
           '    wall::mark("observe", index as u64, result);')
    before('mod.rs','    if let Some((p, first)) = progress {\n        p.posted(first + index);',
           '    wall::mark("task_done", index as u64, result);')
    before('mod.rs','            p.complete_task(first + index, task.bytes());',
           '            wall::mark("status_begin", index as u64, result);')
    after('mod.rs','            p.complete_task(first + index, task.bytes());',
          '            wall::mark("status_end", index as u64, result);')
    after('mod.rs','        // remain live. The shared submission owner also retains admission and file leases.',
          '        wall::mark("retired", 0, 0);')

    before('ring.rs','        // SAFETY: count covers only published SQEs',
           '        super::wall::mark("enter", 0, count as i32);')
    old='unsafe { self.submitter().enter::<libc::sigset_t>(count, 0, 0, None) }'
    replace('ring.rs',old,'let result = '+old+';\n        super::wall::mark("entered", 0, result.as_ref().map_or(-1, |n| *n as i32));\n        result')
    replace('ring.rs','.map(|cqe| (cqe.user_data(), cqe.result()))',
            '.map(|cqe| { super::wall::mark("cqe", cqe.user_data(), cqe.result()); (cqe.user_data(), cqe.result()) })')
    before('ring.rs','                return Ok((cqe.user_data(), cqe.result()));',
           '                super::wall::mark("cqe", cqe.user_data(), cqe.result());')
    before('task.rs','    let fd = types::Fd(file.as_raw_fd());',
           '    super::wall::mark("geometry", iov.len() as u64, iov[0].iov_len as i32);')

    before('task.rs','                // SAFETY: the CQE confirmed every old destination byte is replaceable.',
           '                super::wall::mark("recycle_begin", 0, length as i32);')
    before('task.rs','                #[cfg(test)]\n                RECYCLED_BY_MOVE',
           '                super::wall::mark("recycle_end", 0, moved as i32);')
    before('task.rs','        if self.move_pages {\n            // SAFETY: the charge still owns the private source',
           '        super::wall::mark("publish_begin", u64::from(self.move_pages), length as i32);')
    before('task.rs','            #[cfg(test)]\n            PUBLISHED_BY_MOVE',
           '            super::wall::mark("publish_end", 1, _moved as i32);')
    replace('task.rs','''                    length,
                )
            };
        }
        Ok(())
    }
}

enum HostMemory''','''                    length,
                )
            };
            super::wall::mark("publish_end", 0, 0);
        }
        Ok(())
    }
}

enum HostMemory''')
    before('task.rs','        if self.finish_staging().is_err() {',
           '        super::wall::mark("stage_begin", 0, 0);')
    before('task.rs','        self.result = Some(result);\n        self.late = late;',
           '        super::wall::mark("stage_end", 0, 0);')

    replace('page_publish.rs','''        if !discard_destination
            // SAFETY: every whole destination page belongs to this confirmed prefix.
            // Its complete authoritative new contents are still in src.
            || unsafe { libc::madvise(dst.as_ptr().cast(), whole, libc::MADV_DONTNEED) } == 0
        {''','''        let ready = if discard_destination {
            super::wall::mark("dst_discard_begin", 1, whole as i32);
            // SAFETY: this exclusive prefix has authoritative replacement bytes in src.
            let rc = unsafe { libc::madvise(dst.as_ptr().cast(), whole, libc::MADV_DONTNEED) };
            super::wall::mark("dst_discard_end", 1, rc);
            rc == 0
        } else {
            true
        };
        if ready {''')
    before('page_publish.rs','            // SAFETY: both ranges remain mapped and exclusively owned;',
           '            super::wall::mark("move_begin", u64::from(discard_destination), whole as i32);')
    before('page_publish.rs','            // The kernel returns EAGAIN with the moved prefix on partial success.',
           '            super::wall::mark("move_end", u64::from(discard_destination), i32::try_from(request.moved).unwrap_or(-1));')
    before('pool.rs','        if let Some(owner) = &mut self.spare {',
           '        super::wall::mark("spare_retire_begin", 0, i32::from(self.spare.is_some()));')
    after('pool.rs','        self.spare = None;',
          '        super::wall::mark("spare_retire_end", 0, 0);')
    before('pool.rs','        let reusable = self.buffer.as_ref().is_some_and(Bounce::discard_idle_pages);',
           '        super::wall::mark("idle_discard_begin", 0, 0);')
    after('pool.rs','        let reusable = self.buffer.as_ref().is_some_and(Bounce::discard_idle_pages);',
          '        super::wall::mark("idle_discard_end", 0, i32::from(reusable));')

    marker = directory / 'wall.rs'
    if marker.exists():
        raise ValueError('tracing worktree was not pristine')
    marker.write_text(MARKER)
    for file, contents in edits.items():
        file.write_text(contents)
