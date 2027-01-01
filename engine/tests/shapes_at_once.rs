//! In a process of its own: another test that empties the list of shapes would disturb it.

/// Connections that send a new text at the same moment get one shape for it:
/// a plan kept for the one is there for the others.
#[test]
fn a_new_text_sent_by_many_at_once_is_one_shape() {
    for round in 0..300 {
        let text = format!("SELECT a{round} FROM at_once WHERE id = 1");
        let start = std::sync::Barrier::new(4);
        let ids: Vec<u64> = std::thread::scope(|s| {
            let all: Vec<_> = (0..4)
                .map(|_| {
                    s.spawn(|| {
                        start.wait();
                        beenga_engine::sql::shaped(&text).unwrap().fill.shape.id
                    })
                })
                .collect();
            all.into_iter().map(|t| t.join().unwrap()).collect()
        });
        assert!(ids.iter().all(|i| *i == ids[0]), "{text}: {ids:?}");
    }
}
