use jj_tandem_benchmarks::*;

#[test]
fn detects_lost_changed_and_duplicate_saves() {
    let save = Edit::new(42, 3, 5);
    let bytes = save.bytes(0);
    for (problem, actual) in [
        ("lost", vec![]),
        ("changed", vec![&b"wrong"[..]]),
        ("duplicated", vec![&bytes[..], &bytes[..]]),
    ] {
        let err = save.check(0, &actual).unwrap_err();
        assert_eq!(err, format!("seed 42 {problem} agent-3-save-5 file 0"));
    }
    assert!(save.check(0, &[&bytes]).is_ok());
}

#[test]
fn round_robin_counts_the_backlog_even_when_agents_stall() {
    for agents in [4, 10, 32, 100, 200] {
        for rate in [1, 13, 1000] {
            let end = std::time::Duration::from_secs(3);
            let mut total = 0;
            for agent in 0..agents {
                let n = offered(agent, agents, 3, rate);
                total += n;
                assert!(due(agent, agents, n, rate) >= end);
                if n != 0 {
                    assert!(due(agent, agents, n - 1, rate) < end);
                }
            }
            assert_eq!(total, rate * 3);
        }
    }
}

#[test]
fn seeded_stream_is_stable() {
    let edit = Edit::new(42, 3, 5);
    assert_eq!(edit.path(1), "agent-3/5-1");
    assert_eq!(edit.bytes(1), b"seed 42 agent-3-save-5 file 1\n");
    assert_eq!(edit.files().count(), 3);
    assert_eq!(edit.after_save(), Kind::Read);
}

#[test]
fn different_streams_and_file_counts() {
    use Kind::*;
    for (seed, agent, kinds, counts) in [
        (
            42,
            3,
            [Land, Land, Save, Save, Save, Read],
            [2, 2, 3, 1, 1, 3],
        ),
        (
            u64::MAX,
            4,
            [Save, Save, Save, Land, Save, Land],
            [3, 3, 2, 1, 3, 3],
        ),
    ] {
        for (i, (kind, count)) in kinds.into_iter().zip(counts).enumerate() {
            let edit = Edit::new(seed, agent, i as u64);
            assert_eq!(edit.after_save(), kind);
            assert_eq!(edit.files(), 0..count);
        }
    }
}
