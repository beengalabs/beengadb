//! More shapes than the reader remembers (4096) and more plans than a
//! database keeps (1024), in a process of its own:
//! forgetting them all would disturb tests that count shapes.

use beenga_engine::*;

#[test]
fn more_shapes_than_are_remembered_still_read_and_run_right() {
    let (mut kept, mut fresh) = (Db::in_memory(), Db::in_memory());
    fresh.set_keeping(false);
    for d in [&mut kept, &mut fresh] {
        d.execute("CREATE TABLE member (name VARCHAR(20), points INT)").unwrap();
        for i in 0..60 {
            d.execute(&format!("INSERT INTO member (name, points) VALUES ('m{i}', {})", i * 3)).unwrap();
        }
    }
    for i in 0..5000u64 {
        // Each alias is a shape of its own.
        let sql = format!("SELECT id AS a{i}, points FROM member WHERE id = {}", i % 70);
        assert_eq!(kept.execute(&sql).unwrap(), fresh.execute(&sql).unwrap(), "{sql}");
    }
    let (plans, none) = kept.kept_plans();
    assert!(plans + none <= 1024, "{plans} kept");
    assert!(sql::shapes_kept() <= 4096, "{} shapes remembered", sql::shapes_kept());
    let sql = "SELECT id AS a7, points FROM member WHERE id = 9";
    assert_eq!(kept.execute(sql).unwrap(), fresh.execute(sql).unwrap());
}
