//! Data in and out. A MySQL dump read into a suggested schema and a
//! load script; CSV into INSERTs; a database written out as SQL and CSV that
//! loads back to the same tables, ids and rows.

use beenga_engine::port::{self, DumpVal};
use beenga_engine::{Db, Output};

fn rows(d: &mut Db, sql: &str) -> Vec<String> {
    match d.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}")) {
        Output::Rows { rows, .. } => rows.iter().map(|r| r.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("|")).collect(),
        o => panic!("{sql}: {o:?}"),
    }
}

fn load(script: &str) -> Db {
    let mut d = Db::in_memory();
    d.execute_all(script).unwrap_or_else(|e| panic!("{e}\n---\n{script}"));
    d
}

/// A dump as mysqldump 9 writes it, cut down: settings in /*! */ comments,
/// tables in name order (so children before parents), LOCK TABLES, escapes.
const DUMP: &str = r#"-- MySQL dump 10.13  Distrib 9.5.0, for macos15 (arm64)
--
-- Host: localhost    Database: shop
/*!40101 SET @OLD_CHARACTER_SET_CLIENT=@@CHARACTER_SET_CLIENT */;
/*!50503 SET NAMES utf8mb4 */;
/*!40014 SET @OLD_FOREIGN_KEY_CHECKS=@@FOREIGN_KEY_CHECKS, FOREIGN_KEY_CHECKS=0 */;

DROP TABLE IF EXISTS `customer`;
/*!40101 SET @saved_cs_client     = @@character_set_client */;
CREATE TABLE `customer` (
  `customer_id` int unsigned NOT NULL AUTO_INCREMENT,
  `name` varchar(100) NOT NULL,
  `email` varchar(200) DEFAULT NULL,
  `tier` enum('basic','gold') NOT NULL DEFAULT 'basic',
  `prefs` json DEFAULT NULL,
  `created` datetime NOT NULL DEFAULT CURRENT_TIMESTAMP,
  `photo` blob,
  PRIMARY KEY (`customer_id`),
  UNIQUE KEY `email` (`email`)
) ENGINE=InnoDB AUTO_INCREMENT=4 DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci COMMENT='people who buy';
/*!40101 SET character_set_client = @saved_cs_client */;

LOCK TABLES `customer` WRITE;
/*!40000 ALTER TABLE `customer` DISABLE KEYS */;
INSERT INTO `customer` VALUES (1,'Ann O\'Neil','ann@x.com','gold','{\"a\": 1}','2026-01-02 03:04:05',_binary 'PNG\0x'),(3,'Bob \\ \"B\"','bob@x.com','basic',NULL,'2026-02-03 00:00:00',NULL);
/*!40000 ALTER TABLE `customer` ENABLE KEYS */;
UNLOCK TABLES;

DROP TABLE IF EXISTS `line`;
CREATE TABLE `line` (
  `id` bigint NOT NULL AUTO_INCREMENT,
  `order_id` int NOT NULL,
  `product_id` int NOT NULL,
  `qty` smallint NOT NULL,
  `price` decimal(10,2) NOT NULL,
  PRIMARY KEY (`id`),
  KEY `order_id` (`order_id`),
  KEY `product_id` (`product_id`),
  CONSTRAINT `line_ibfk_1` FOREIGN KEY (`order_id`) REFERENCES `orders` (`id`) ON DELETE CASCADE,
  CONSTRAINT `line_ibfk_2` FOREIGN KEY (`product_id`) REFERENCES `product` (`id`),
  CONSTRAINT `line_chk_1` CHECK ((`qty` > 0))
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;

LOCK TABLES `line` WRITE;
INSERT INTO `line` VALUES (1,10,7,2,9.99),(2,10,8,1,100.00),(5,11,7,3,9.99);
UNLOCK TABLES;

DROP TABLE IF EXISTS `orders`;
CREATE TABLE `orders` (
  `id` int NOT NULL AUTO_INCREMENT,
  `customer_id` int unsigned NOT NULL,
  `placed` date NOT NULL,
  `note` text,
  `referred_by` int unsigned DEFAULT NULL,
  PRIMARY KEY (`id`),
  KEY `customer_id` (`customer_id`),
  KEY `referred_by` (`referred_by`),
  CONSTRAINT `orders_ibfk_1` FOREIGN KEY (`customer_id`) REFERENCES `customer` (`customer_id`) ON DELETE CASCADE,
  CONSTRAINT `orders_ibfk_2` FOREIGN KEY (`referred_by`) REFERENCES `customer` (`customer_id`) ON DELETE SET NULL
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;

LOCK TABLES `orders` WRITE;
INSERT INTO `orders` VALUES (10,1,'2026-03-01','first\nline two',NULL),(11,3,'2026-03-02',NULL,1);
UNLOCK TABLES;

DROP TABLE IF EXISTS `product`;
CREATE TABLE `product` (
  `id` int NOT NULL AUTO_INCREMENT,
  `sku` char(8) NOT NULL,
  `title` varchar(200) NOT NULL,
  `weight` double DEFAULT NULL,
  `active` tinyint(1) NOT NULL DEFAULT '1',
  PRIMARY KEY (`id`),
  UNIQUE KEY `sku` (`sku`),
  FULLTEXT KEY `title` (`title`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;

LOCK TABLES `product` WRITE;
INSERT INTO `product` VALUES (7,'PEN-0001','Pen, blue',0.015,1),(8,'BOOK-002','A 100% \"true\" book',-1.5e-3,0);
UNLOCK TABLES;

DROP TABLE IF EXISTS `tag`;
CREATE TABLE `tag` (
  `product_id` int NOT NULL,
  `label` varchar(30) NOT NULL,
  PRIMARY KEY (`product_id`,`label`),
  CONSTRAINT `tag_fk` FOREIGN KEY (`product_id`) REFERENCES `product` (`id`) ON DELETE CASCADE
) ENGINE=InnoDB;

LOCK TABLES `tag` WRITE;
INSERT INTO `tag` (`product_id`, `label`) VALUES (7,'office'),(7,'blue'),(8,'paper');
UNLOCK TABLES;

--
-- Final view structure for view `big_orders`
--
/*!50001 DROP VIEW IF EXISTS `big_orders`*/;
/*!50001 CREATE ALGORITHM=UNDEFINED VIEW `big_orders` AS select 1 AS `x` */;

DELIMITER ;;
/*!50003 CREATE*/ /*!50017 DEFINER=`root`@`localhost`*/ /*!50003 TRIGGER `t1` BEFORE INSERT ON `line` FOR EACH ROW SET NEW.qty = NEW.qty */;;
DELIMITER ;
/*!40014 SET FOREIGN_KEY_CHECKS=@OLD_FOREIGN_KEY_CHECKS */;
-- Dump completed on 2026-12-22 10:00:00
"#;

#[test]
fn a_mysql_dump_is_read_whole() {
    let d = port::read_mysql_dump(DUMP.as_bytes()).unwrap();
    let names: Vec<&str> = d.tables.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["customer", "line", "orders", "product", "tag"]);
    let c = d.table("customer").unwrap();
    assert_eq!(c.pk, ["customer_id"]);
    assert_eq!(c.comment.as_deref(), Some("people who buy"));
    assert_eq!(c.col("tier").unwrap().args, ["basic", "gold"]);
    assert_eq!(c.col("created").unwrap().default, Some(None), "CURRENT_TIMESTAMP is an expression");
    let line = d.table("line").unwrap();
    assert_eq!(line.fks.len(), 2);
    assert_eq!(line.fks[0].on_delete, "cascade");
    assert_eq!(line.fks[1].on_delete, "restrict");
    assert_eq!(line.checks, [(Some("line_chk_1".to_string()), "(`qty` > 0)".to_string())]);
    assert_eq!(d.table("tag").unwrap().pk, ["product_id", "label"]);
    // Values: escapes, _binary, NULL, exponents.
    let rows = &d.rows["customer"][0].rows;
    assert_eq!(rows[0][1], DumpVal::Text("Ann O'Neil".into()));
    assert_eq!(rows[0][4], DumpVal::Text("{\"a\": 1}".into()));
    assert_eq!(rows[0][6], DumpVal::Bin(b"PNG\0x".to_vec()));
    assert_eq!(rows[1][1], DumpVal::Text("Bob \\ \"B\"".into()));
    assert_eq!(d.rows["orders"][0].rows[0][3], DumpVal::Text("first\nline two".into()));
    assert_eq!(d.rows["product"][0].rows[1][3], DumpVal::Num("-1.5e-3".into()));
    assert_eq!(d.rows["tag"][0].cols.as_deref(), Some(&["product_id".to_string(), "label".to_string()][..]));
    // The view and trigger sat in /*! */ comments: nothing is left of them.
    assert!(d.notes.is_empty(), "{:?}", d.notes);
}

#[test]
fn the_suggestion_takes_owners_from_cascading_keys() {
    let d = port::read_mysql_dump(DUMP.as_bytes()).unwrap();
    let plan = port::suggest(&d);
    let get = |n: &str| plan.iter().find(|p| p.name == n).unwrap_or_else(|| panic!("{n}"));
    // Owners and linked tables come first.
    let order: Vec<&str> = plan.iter().map(|p| p.name.as_str()).collect();
    let pos = |n: &str| order.iter().position(|x| *x == n).unwrap();
    assert!(pos("customer") < pos("orders") && pos("orders") < pos("line") && pos("product") < pos("line") && pos("product") < pos("tag"));
    assert_eq!(get("orders").parent.as_deref(), Some("customer"));
    assert_eq!(get("line").parent.as_deref(), Some("orders"));
    assert_eq!(get("line").also, ["product"]);
    // A foreign key that allows NULL stays a plain column, and says so.
    assert!(get("orders").also.is_empty());
    let on = |n: &str, part: &str| get(n).notes.iter().any(|x| x.contains(part));
    assert!(on("orders", "referred_by is a foreign key to customer that allows NULL"), "{:?}", get("orders").notes);
    assert!(on("customer", "primary key customer_id becomes id"));
    assert!(get("customer").sql.contains("`tier` ENUM('basic', 'gold') NOT NULL DEFAULT 'basic'"), "{}", get("customer").sql);
    assert!(!on("customer", "JSON"));
    assert!(on("customer", "created: its default is an expression, left out: it is NOT NULL, so an INSERT must now give it a value"));
    assert!(on("customer", "photo (BLOB) left out"));
    assert!(on("line", "order_id is the link orders_id here"));
    assert!(on("product", "FULLTEXT"));
    assert!(on("tag", "primary key (product_id, label) isn't one whole-number column"));
    assert!(get("tag").sql.contains("UNIQUE INDEX `primary_key` (`label`)") || get("tag").sql.contains("IN `product`"));
    assert_eq!(get("tag").parent.as_deref(), Some("product"));
    // The text the person edits parses as this engine's SQL.
    let text = port::suggestion_text(&d);
    beenga_engine::sql::parse(&text).unwrap_or_else(|e| panic!("{e}\n{text}"));
}

/// Two tables whose cascading keys point at each other: only one can own
/// the other. Found missing by a deliberate break.
/// (Each has a column of its own: a table of nothing but keys that become
/// IN and ALSO is suggested with no columns, which doesn't load. Open.)
#[test]
fn cascading_keys_in_a_loop_make_one_owner_not_two() {
    let dump = "CREATE TABLE `a` (\n  `id` int NOT NULL AUTO_INCREMENT,\n  `b_id` int NOT NULL,\n  `x` int NOT NULL,\n  PRIMARY KEY (`id`),\n  CONSTRAINT `ab` FOREIGN KEY (`b_id`) REFERENCES `b` (`id`) ON DELETE CASCADE\n) ENGINE=InnoDB;\n\
                CREATE TABLE `b` (\n  `id` int NOT NULL AUTO_INCREMENT,\n  `a_id` int NOT NULL,\n  `y` int NOT NULL,\n  PRIMARY KEY (`id`),\n  CONSTRAINT `ba` FOREIGN KEY (`a_id`) REFERENCES `a` (`id`) ON DELETE CASCADE\n) ENGINE=InnoDB;\n";
    let d = port::read_mysql_dump(dump.as_bytes()).unwrap();
    let plan = port::suggest(&d);
    assert_eq!(plan.len(), 2);
    let owned: Vec<&str> = plan.iter().filter(|p| p.parent.is_some()).map(|p| p.name.as_str()).collect();
    assert_eq!(owned.len(), 1, "{plan:?}");
    assert!(plan.iter().any(|p| p.notes.iter().any(|n| n.contains("would make a loop of owners"))), "{plan:?}");
    let text = port::suggestion_text(&d);
    beenga_engine::sql::parse(&text).unwrap_or_else(|e| panic!("{e}\n{text}"));
    port::load_script(&d, &text, false, &mut Vec::new()).unwrap();
}

#[test]
fn a_dump_loads_with_its_ids_owners_and_values() {
    let d = port::read_mysql_dump(DUMP.as_bytes()).unwrap();
    let schema = port::suggestion_text(&d);
    // The BLOB column has no place: the load refuses until told.
    let err = port::load_script(&d, &schema, false, &mut Vec::new()).unwrap_err();
    assert!(err.contains("column customer.photo"), "{err}");
    let mut script = Vec::new();
    let said = port::load_script(&d, &schema, true, &mut script).unwrap();
    assert!(said.contains(&"line: 3 rows".to_string()), "{said:?}");
    let script = String::from_utf8(script).unwrap();
    let mut db = load(&script);
    assert_eq!(rows(&mut db, "SELECT id, name, email, tier FROM customer ORDER BY id"), ["1|Ann O'Neil|ann@x.com|gold", "3|Bob \\ \"B\"|bob@x.com|basic"]);
    assert_eq!(rows(&mut db, "SELECT prefs FROM customer WHERE id = 1"), ["{\"a\": 1}"]);
    assert_eq!(rows(&mut db, "SELECT id, customer_id, placed, note, referred_by FROM orders ORDER BY id"), ["10|1|2026-03-01|first\nline two|NULL", "11|3|2026-03-02|NULL|1"]);
    assert_eq!(rows(&mut db, "SELECT id, orders_id, product_id, qty, price FROM line ORDER BY id"), ["1|10|7|2|9.99", "2|10|8|1|100.00", "5|11|7|3|9.99"]);
    assert_eq!(rows(&mut db, "SELECT sku, title, weight, active FROM product ORDER BY id"), ["PEN-0001|Pen, blue|0.015|1", "BOOK-002|A 100% \"true\" book|-0.0015|0"]);
    assert_eq!(rows(&mut db, "SELECT product_id, label FROM tag ORDER BY product_id, label"), ["7|blue", "7|office", "8|paper"]);
    // The ENUM and the line's CHECK hold.
    assert!(db.execute("UPDATE customer SET tier = 'silver' WHERE id = 1").is_err());
    assert!(db.execute("UPDATE line SET qty = 0 WHERE id = 1").is_err());
    // ALSO: a product a line links to can't go; IN: a customer takes its orders and their lines.
    assert!(db.execute("DELETE FROM product WHERE id = 8").is_err());
    db.execute("DELETE FROM customer WHERE id = 1").unwrap();
    assert_eq!(rows(&mut db, "SELECT id FROM line ORDER BY id"), ["5"]);
    // New rows count on from MySQL's AUTO_INCREMENT=4, past the deleted 2 and 3... and past 3, the largest loaded.
    assert!(script.contains("ALTER TABLE `customer` AUTO_INCREMENT = 4;"), "the dump's next id isn't carried");
    assert!(db.execute("INSERT INTO customer (name) VALUES ('Cy')").is_err(), "created is NOT NULL and its default is gone");
    db.execute("INSERT INTO customer (name, created) VALUES ('Cy', '2026-12-23 00:00:00')").unwrap();
    assert_eq!(rows(&mut db, "SELECT id FROM customer WHERE name = 'Cy'"), ["4"]);
    // A next id past the rows, as after deleting the last ones in MySQL.
    let gap = DUMP.replace("AUTO_INCREMENT=4 DEFAULT CHARSET", "AUTO_INCREMENT=9 DEFAULT CHARSET");
    let d2 = port::read_mysql_dump(gap.as_bytes()).unwrap();
    assert_eq!(d2.table("customer").unwrap().auto_increment, Some(9));
    let mut s2 = Vec::new();
    port::load_script(&d2, &port::suggestion_text(&d2), true, &mut s2).unwrap();
    let mut db2 = load(&String::from_utf8(s2).unwrap());
    db2.execute("INSERT INTO customer (name, created) VALUES ('Dee', '2026-12-23 00:00:00')").unwrap();
    assert_eq!(rows(&mut db2, "SELECT id FROM customer WHERE name = 'Dee'"), ["9"]);
}

#[test]
fn the_load_follows_the_schema_the_person_changed() {
    let d = port::read_mysql_dump(DUMP.as_bytes()).unwrap();
    let schema = port::suggestion_text(&d);
    // Keep product and line apart: line links to orders rather than living in them,
    // and the customer's photo column is gone on purpose.
    let edited = schema.replace("CREATE TABLE `line` IN `orders` ALSO `product`", "CREATE TABLE `line` ALSO `orders`, `product`");
    assert_ne!(edited, schema);
    let mut script = Vec::new();
    port::load_script(&d, &edited, true, &mut script).unwrap();
    let mut db = load(&String::from_utf8(script).unwrap());
    assert_eq!(rows(&mut db, "SELECT id, orders_id, product_id FROM line ORDER BY id"), ["1|10|7", "2|10|8", "5|11|7"]);
    // Now an order with lines can't be deleted.
    assert!(db.execute("DELETE FROM orders WHERE id = 10").is_err());
    // A table left out of the schema is named, unless told to drop it.
    let without_tag: String = edited.split("\n\n").filter(|b| !b.contains("CREATE TABLE `tag`")).collect::<Vec<_>>().join("\n\n");
    let err = port::load_script(&d, &without_tag, false, &mut Vec::new()).unwrap_err();
    assert!(err.contains("table tag (3 rows)"), "{err}");
    // A schema with other statements is refused.
    assert!(port::load_script(&d, "DELETE FROM customer;", true, &mut Vec::new()).is_err());
}

#[test]
fn csv_reads_quotes_line_breaks_and_nulls() {
    let recs = port::read_csv("a,b,c\r\n1,\"x, \"\"y\"\"\",\n2,\"\",\\N\n3,\"two\nlines\",z").unwrap();
    let want: Vec<Vec<Option<&str>>> = vec![
        vec![Some("a"), Some("b"), Some("c")],
        vec![Some("1"), Some("x, \"y\""), None],
        vec![Some("2"), Some(""), None],
        vec![Some("3"), Some("two\nlines"), Some("z")],
    ];
    let got: Vec<Vec<Option<&str>>> = recs.iter().map(|r| r.iter().map(|v| v.as_deref()).collect()).collect();
    assert_eq!(got, want);
    assert!(port::read_csv("a\n\"open").is_err());
    assert!(port::read_csv("a\n\"x\"y").is_err());
}

#[test]
fn csv_loads_through_inserts() {
    let mut db = Db::in_memory();
    db.execute("CREATE TABLE person (name VARCHAR(40) NOT NULL, born DATE, score DECIMAL(6,2), note TEXT, ok BOOL)").unwrap();
    let csv = "Name,born,score,note,ok\nAnn,2000-01-31,12.5,\"said \"\"hi\"\", then left\",1\nBob,,7,\"\",false\n";
    let mut sql = Vec::new();
    assert_eq!(port::csv_to_sql("person", csv, &mut sql).unwrap(), 2);
    db.execute_all(&String::from_utf8(sql).unwrap()).unwrap();
    assert_eq!(rows(&mut db, "SELECT id, name, born, score, note, ok FROM person ORDER BY id"), ["1|Ann|2000-01-31|12.50|said \"hi\", then left|1", "2|Bob|NULL|7.00||0"]);
    // A record with too few fields names its line.
    let err = port::csv_to_sql("person", "name,born\nAnn\n", &mut Vec::new()).unwrap_err();
    assert!(err.contains("record 2"), "{err}");
    // More than one batch.
    let mut big = String::from("name\n");
    for i in 0..1234 {
        big += &format!("p{i}\n");
    }
    let mut sql = Vec::new();
    port::csv_to_sql("person", &big, &mut sql).unwrap();
    db.execute_all(&String::from_utf8(sql).unwrap()).unwrap();
    assert_eq!(rows(&mut db, "SELECT COUNT(*) FROM person"), ["1236"]);
}

/// A database with every kind of thing an export must carry.
fn rich() -> Db {
    let mut d = Db::in_memory();
    d.execute_all(
        "CREATE TABLE customer (name VARCHAR(50) NOT NULL, email TEXT, joined TIMESTAMP, UNIQUE INDEX by_email (email)) COMMENT 'buyers';
         CREATE TABLE product (title TEXT NOT NULL, price DECIMAL(10,2) NOT NULL DEFAULT 0, weight DOUBLE, CHECK (price >= 0));
         CREATE TABLE orders IN customer (placed DATE NOT NULL, paid BOOL NOT NULL DEFAULT false, INDEX by_placed (placed));
         CREATE TABLE line IN orders ALSO product (qty INT NOT NULL, each DECIMAL(10,2) NOT NULL, total DECIMAL(12,2) AS (qty * each) STORED COMMENT 'worked out');
         INSERT INTO customer (name, email, joined) VALUES ('Ann', 'a@x', '2026-01-02 03:04:05.123456'), ('Bob''s', NULL, NULL), ('C\\\\d', 'c@x', '1999-12-31 23:59:59');
         INSERT INTO product (title, price, weight) VALUES ('pen', 1.50, 0.015), ('line\nbreak', 0, 1e300), ('gone', 3, NULL);
         INSERT INTO orders (customer_id, placed, paid) VALUES (1, '2026-03-01', true), (1, '2026-03-02', false), (3, '2026-03-03', true);
         INSERT INTO line (orders_id, product_id, qty, each) VALUES (1, 1, 2, 1.50), (1, 2, 1, 0), (3, 1, 10, 1.25);
         DELETE FROM product WHERE id = 3;
         DELETE FROM customer WHERE id = 2;
         CREATE TOP LIST biggest ON orders BY SUM(line.qty);
         CREATE TOP LIST busiest ON customer BY COUNT(orders.*);",
    )
    .unwrap();
    d
}

fn every_row(d: &mut Db) -> Vec<String> {
    let names: Vec<String> = d.tables().map(|t| t.name.clone()).collect();
    let mut out = Vec::new();
    for n in names {
        out.push(format!("== {n}"));
        out.extend(rows(d, &format!("SELECT * FROM {n} ORDER BY id")));
        out.extend(rows(d, &format!("DESCRIBE {n}")));
        out.push(format!("{:?}", d.index_defs(&n)));
    }
    out.extend(rows(d, "SHOW TOP LISTS"));
    out
}

#[test]
fn an_export_loads_back_the_same() {
    let mut a = rich();
    let mut sql = Vec::new();
    let said = port::export_sql(&mut a, &mut sql).unwrap();
    assert_eq!(said, ["customer: 2 rows", "orders: 3 rows", "product: 2 rows", "line: 3 rows"]);
    let sql = String::from_utf8(sql).unwrap();
    let mut b = load(&sql);
    assert_eq!(every_row(&mut a), every_row(&mut b));
    for t in a.tables().map(|t| t.name.clone()).collect::<Vec<_>>() {
        let (x, y) = (a.table(&t).unwrap().clone(), b.table(&t).unwrap().clone());
        assert_eq!((x.parent, x.also, x.columns, x.comment, x.checks), (y.parent, y.also, y.columns, y.comment, y.checks), "{t}");
    }
    // Kept totals and top lists answer the same.
    for q in ["SELECT customer_id, COUNT(*) FROM orders GROUP BY customer_id ORDER BY customer_id", "SELECT SUM(total) FROM line", "SELECT id FROM product ORDER BY id"] {
        assert_eq!(rows(&mut a, q), rows(&mut b, q), "{q}");
    }
    // The next ids are the same on both, gaps included.
    for d in [&mut a, &mut b] {
        d.execute("INSERT INTO customer (name) VALUES ('new')").unwrap();
        d.execute("INSERT INTO product (title) VALUES ('new')").unwrap();
    }
    assert_eq!(rows(&mut a, "SELECT MAX(id) FROM customer"), rows(&mut b, "SELECT MAX(id) FROM customer"));
    assert_eq!(rows(&mut a, "SELECT MAX(id) FROM product"), rows(&mut b, "SELECT MAX(id) FROM product"));
    // An export of the loaded copy is the same text.
    let mut again = Vec::new();
    let mut c = load(&sql);
    port::export_sql(&mut c, &mut again).unwrap();
    assert_eq!(String::from_utf8(again).unwrap(), sql);
}

#[test]
fn a_table_goes_out_as_csv_and_back() {
    let mut a = rich();
    let mut csv = Vec::new();
    assert_eq!(port::export_csv(&mut a, "customer", &mut csv).unwrap(), 2);
    let csv = String::from_utf8(csv).unwrap();
    assert_eq!(csv, "id,name,email,joined\n1,Ann,a@x,2026-01-02 03:04:05.123456\n3,C\\d,c@x,1999-12-31 23:59:59\n");
    let mut b = Db::in_memory();
    b.execute("CREATE TABLE customer (name VARCHAR(50) NOT NULL, email TEXT, joined TIMESTAMP)").unwrap();
    let mut sql = Vec::new();
    port::csv_to_sql("customer", &csv, &mut sql).unwrap();
    b.execute_all(&String::from_utf8(sql).unwrap()).unwrap();
    assert_eq!(rows(&mut a, "SELECT id, name, email, joined FROM customer ORDER BY id"), rows(&mut b, "SELECT id, name, email, joined FROM customer ORDER BY id"));
    // NULL and empty text stay apart.
    let mut p = Db::in_memory();
    p.execute_all("CREATE TABLE t (a TEXT, b TEXT); INSERT INTO t (a, b) VALUES ('', NULL), (' x', 'a,b')").unwrap();
    let mut out = Vec::new();
    port::export_csv(&mut p, "t", &mut out).unwrap();
    assert_eq!(String::from_utf8(out).unwrap(), "id,a,b\n1,\"\",\n2,\" x\",\"a,b\"\n");
    assert!(port::export_csv(&mut p, "nope", &mut Vec::new()).is_err());
    // The text \N is quoted, so it doesn't come back as NULL (found by a deliberate break).
    let mut n = Db::in_memory();
    n.execute_all("CREATE TABLE t (a TEXT); INSERT INTO t (a) VALUES ('\\\\N'), (NULL)").unwrap();
    assert_eq!(rows(&mut n, "SELECT a FROM t ORDER BY id"), ["\\N", "NULL"]);
    let mut out = Vec::new();
    port::export_csv(&mut n, "t", &mut out).unwrap();
    let out = String::from_utf8(out).unwrap();
    assert_eq!(out, "id,a\n1,\"\\N\"\n2,\n");
    let mut back = Db::in_memory();
    back.execute("CREATE TABLE t (a TEXT)").unwrap();
    let mut sql = Vec::new();
    port::csv_to_sql("t", &out, &mut sql).unwrap();
    back.execute_all(&String::from_utf8(sql).unwrap()).unwrap();
    assert_eq!(rows(&mut back, "SELECT a FROM t ORDER BY id"), ["\\N", "NULL"]);
}

#[test]
fn a_dump_with_raw_binary_bytes_is_read() {
    // mysqldump without --hex-blob writes a BLOB's bytes as they are.
    let mut dump = b"CREATE TABLE `f` (`id` int NOT NULL, `b` blob, `t` text, PRIMARY KEY (`id`));\nINSERT INTO `f` VALUES (1,'".to_vec();
    dump.extend([0x89, b'P', 0xff, 0xfe, b'\\', b'\'', 0x00]);
    dump.extend(b"','caf\xc3\xa9'),(2,NULL,'ok');\n");
    let d = port::read_mysql_dump(&dump).unwrap();
    let r = &d.rows["f"][0].rows;
    assert_eq!(r[0][1], DumpVal::Bin(vec![0x89, b'P', 0xff, 0xfe, b'\'', 0x00]));
    assert_eq!(r[0][2], DumpVal::Text("café".into()));
    assert_eq!(r[1][1], DumpVal::Null);
    // A CREATE TABLE that isn't UTF-8 is refused by name.
    let bad = b"CREATE TABLE `x\xff` (`a` int);".to_vec();
    assert!(port::read_mysql_dump(&bad).unwrap_err().contains("isn't UTF-8"));
}

#[test]
fn statements_split_on_delimiters_quotes_and_comments() {
    let s = port::split_statements("SELECT 'a;b'; -- c;\nSELECT \"x\\\";\" # d;\n;/* e; */SELECT `f;`;\nDELIMITER ;;\nSELECT 1;;\nDELIMITER ;\nSELECT 2");
    assert_eq!(s, ["SELECT 'a;b'", "SELECT \"x\\\";\"", "SELECT `f;`", "SELECT 1", "SELECT 2"]);
}

#[test]
fn literals_put_back_the_same_value() {
    let mut d = Db::in_memory();
    d.execute("CREATE TABLE v (t TEXT, x DOUBLE, n DECIMAL(38,10), i BIGINT, b BOOL, dt DATE, ts TIMESTAMP)").unwrap();
    let texts = ["", "'", "''", "\\", "\\n", "a\\%b", "line\nbreak", "tab\t", "\u{0}", "é😀", "\\'"];
    for t in texts {
        let sql = format!("INSERT INTO v (t) VALUES ({})", port::literal(&beenga_engine::Value::Text(t.into())));
        d.execute(&sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    let got: Vec<String> = match d.execute("SELECT t FROM v ORDER BY id").unwrap() {
        Output::Rows { rows, .. } => rows.iter().map(|r| r[0].to_string()).collect(),
        _ => unreachable!(),
    };
    assert_eq!(got, texts);
    for x in [0.1, -1.5e-300, 1e300, 123456789.125, f64::MIN_POSITIVE] {
        let sql = format!("INSERT INTO v (x) VALUES ({})", port::literal(&beenga_engine::Value::Double(x)));
        d.execute(&sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        let back = rows(&mut d, "SELECT x FROM v ORDER BY id DESC LIMIT 1");
        assert_eq!(back, [beenga_engine::Value::Double(x).to_string()], "{x}");
    }
}

#[test]
fn the_next_id_can_be_raised_and_lasts() {
    let (mut d, _) = Db::open_on(Box::new(beenga_engine::Mem::default())).unwrap();
    d.execute_all("CREATE TABLE t (a INT); INSERT INTO t (a) VALUES (1), (2)").unwrap();
    assert_eq!(d.next_id("t"), Some(3));
    d.execute("ALTER TABLE t AUTO_INCREMENT = 10").unwrap();
    assert_eq!(d.next_id("t"), Some(10));
    // Never lowered: an id may already be in use elsewhere.
    d.execute("ALTER TABLE t AUTO_INCREMENT 5").unwrap();
    assert_eq!(d.next_id("t"), Some(10));
    // A rollback takes it back.
    d.execute_all("BEGIN; ALTER TABLE t AUTO_INCREMENT = 50; ROLLBACK").unwrap();
    assert_eq!(d.next_id("t"), Some(10));
    // It is in the log: a restart keeps it.
    let mut d = Db::open_on(d.into_medium().unwrap()).unwrap().0;
    assert_eq!(d.next_id("t"), Some(10));
    d.execute("INSERT INTO t (a) VALUES (3)").unwrap();
    assert_eq!(rows(&mut d, "SELECT id FROM t ORDER BY id"), ["1", "2", "10"]);
    assert!(d.execute("ALTER TABLE t AUTO_INCREMENT = 0").is_err());
    assert!(d.execute("ALTER TABLE nope AUTO_INCREMENT = 3").is_err());
    // Other changes to the table are ALTER TABLE's own now (tests/alter.rs).
    d.execute("ALTER TABLE t ADD COLUMN b INT").unwrap();
}

/// The commands, on files, as a person runs them.
#[cfg(feature = "server")]
#[test]
fn the_commands_work_on_files() {
    use std::process::Command;
    let dir = std::env::temp_dir().join(format!("beenga-port-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let exe = env!("CARGO_BIN_EXE_beengad");
    let run = |args: &[&str]| {
        let o = Command::new(exe).args(args).env_remove("SERVER_KEYS").output().unwrap();
        assert!(o.status.success(), "{args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8(o.stdout).unwrap()
    };
    // A data file as the server leaves it.
    let data = dir.join("data.beenga");
    {
        let (mut d, _) = Db::open(&data, beenga_engine::Flush::Never).unwrap();
        let mut r = rich();
        let mut sql = Vec::new();
        port::export_sql(&mut r, &mut sql).unwrap();
        d.execute_all(&String::from_utf8(sql).unwrap()).unwrap();
    }
    let exported = run(&["--export", data.to_str().unwrap()]);
    let mut back = load(&exported);
    assert_eq!(every_row(&mut back), every_row(&mut rich()));
    let csv = run(&["--export-csv", data.to_str().unwrap(), "product"]);
    assert!(csv.starts_with("id,title,price,weight\n1,pen,1.50,0.015\n"), "{csv}");
    // A dump, its suggestion, and the load script from it.
    let dump = dir.join("shop.sql");
    std::fs::write(&dump, DUMP).unwrap();
    let suggestion = run(&["--from-mysql", dump.to_str().unwrap()]);
    let schema = dir.join("schema.sql");
    std::fs::write(&schema, &suggestion).unwrap();
    let refused = Command::new(exe).args(["--from-mysql", dump.to_str().unwrap(), "--schema", schema.to_str().unwrap()]).output().unwrap();
    assert!(!refused.status.success() && String::from_utf8_lossy(&refused.stderr).contains("customer.photo"));
    let script = run(&["--from-mysql", dump.to_str().unwrap(), "--schema", schema.to_str().unwrap(), "--drop-unplaced"]);
    let mut db = load(&script);
    assert_eq!(rows(&mut db, "SELECT COUNT(*) FROM line"), ["3"]);
    // CSV in.
    let people = dir.join("people.csv");
    std::fs::write(&people, "name,email\nDee,d@x\n").unwrap();
    let ins = run(&["--csv-to-sql", "customer", people.to_str().unwrap()]);
    db.execute_all(&ins).unwrap_err(); // created has no value: NOT NULL, as the suggestion said
    std::fs::remove_dir_all(&dir).unwrap();
}
