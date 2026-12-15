use super::*;

#[test]
fn frozen_tent_slice_geometry_bounds_count_and_folds_only_short_tails() {
    for (length, base, cap, expected) in [
        (1, 64, 64, vec![1]),
        (64, 64, 64, vec![64]),
        (65, 64, 64, vec![65]),
        (79, 64, 64, vec![79]),
        (80, 64, 64, vec![64, 16]),
        (128, 64, 64, vec![64, 64]),
        (129, 64, 64, vec![64, 65]),
        (1025, 64, 4, vec![320, 320, 385]),
        (1025, 64, 2, vec![576, 449]),
        (5 << 20, 64 << 10, 5, vec![1 << 20; 5]),
        (
            (1 << 20) + 1,
            64 << 10,
            5,
            vec![256 << 10, 256 << 10, 256 << 10, (256 << 10) + 1],
        ),
        (
            (1 << 20) + (64 << 10) - 1,
            64 << 10,
            5,
            vec![256 << 10, 256 << 10, 256 << 10, (320 << 10) - 1],
        ),
        (
            (1 << 20) + (64 << 10),
            64 << 10,
            5,
            vec![256 << 10, 256 << 10, 256 << 10, 256 << 10, 64 << 10],
        ),
        (
            (256 << 10) + 1,
            64 << 10,
            64,
            vec![64 << 10, 64 << 10, 64 << 10, (64 << 10) + 1],
        ),
        (32 << 20, 64 << 10, 64, vec![512 << 10; 64]),
        (32 << 20, 64 << 10, 32, vec![1 << 20; 32]),
    ] {
        let (block, count) = plan_rdma_slices(length, base, cap).unwrap();
        let slices = slice_ranges(length, base, cap).unwrap();
        println!("ORBITE_RDMA_GEOMETRY {length} {base} {cap} {block} {count}");
        assert_eq!(slices.len(), count);
        assert_eq!(
            slices.iter().map(|&(_, len)| len).collect::<Vec<_>>(),
            expected
        );
        assert_eq!(slices.iter().map(|&(_, len)| len).sum::<usize>(), length);
    }

    for (length, base, cap) in [
        (0, 64, 64),
        (64, 0, 64),
        (64, 64, 0),
        (64, (64 << 20) + 1, 64),
        (64, 64, 65),
    ] {
        assert!(matches!(
            plan_rdma_slices(length, base, cap),
            Err(Error::InvalidRange)
        ));
    }
}
