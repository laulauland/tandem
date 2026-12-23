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
    assert_eq!(edit.path(1), "agent-3/5/1");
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

#[test]
fn counters_are_summed_by_one_label() {
    let page = "# TYPE x counter\n\
        x_total{route=\"/a\",status=\"200\"} 3\n\
        x_total{route=\"/b\",status=\"200\"} 4\n\
        x_total{route=\"/b\",status=\"503\"} 1\n\
        x_total_other{route=\"/b\",status=\"503\"} 9\n\
        x_total 5\n";
    let sums = |label| Vec::from_iter(sum_by(page, "x_total", label));
    assert_eq!(sums("status"), [("200".into(), 7), ("503".into(), 1)]);
    assert_eq!(sums("route"), [("/a".into(), 3), ("/b".into(), 5)]);
    assert_eq!(sums("method"), []);
}

#[test]
fn processor_time_is_read_from_proc() {
    let stat = "7 (a (b) c) S 1 2 3 4 5 6 7 8 9 10 120 34 900 900 20 0 5 0";
    assert_eq!(process_ticks(stat), Some(154));
    assert_eq!(process_ticks("7 (gone) Z"), None);
    let machine = "cpu  10 1 5 1000 50 2 3 4 10 1\ncpu0 1 1 1 1 1 1 1 1 1 1\n";
    assert_eq!(machine_ticks(machine), Some(25));
    let status = "Name:\tx\nThreads:\t12\nVmRSS:\t  345 kB\n";
    assert_eq!(proc_field(status, "Threads"), Some(12));
    assert_eq!(proc_field(status, "VmRSS"), Some(345));
    assert_eq!(proc_field(status, "Pss"), None);
}
