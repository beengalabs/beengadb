//! Links with the app's own column names, as ORMs name foreign keys
//! (`user_id`, `authorId`), made in CREATE TABLE or by ALTER TABLE ... ADD
//! FOREIGN KEY; tables of only links; foreign keys that can't be links kept
//! as plain columns.

use beenga_engine::db::Paging;
use beenga_engine::log::{Disk, Mem};
use beenga_engine::*;

fn db() -> Db {
    Db::open_on(Box::new(Mem::default())).unwrap().0
}

fn ok(d: &mut Db, s: &str) -> Output {
    d.execute_all(s).unwrap_or_else(|e| panic!("{s}: {e}")).pop().unwrap()
}

fn no(d: &mut Db, s: &str) -> String {
    match d.execute_all(s) {
        Ok(o) => panic!("{s}: should be refused, got {o:?}"),
        Err(e) => e.to_string(),
    }
}

fn rows(d: &mut Db, s: &str) -> Vec<String> {
    ok(d, s).rows().iter().map(|r| r.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("|")).collect()
}

fn fields(d: &mut Db, t: &str) -> Vec<String> {
    rows(d, &format!("DESCRIBE `{t}`")).into_iter().map(|r| r.split('|').next().unwrap().to_string()).collect()
}

/// A schema as Prisma's migrations send it: tables first, keys after.
const PRISMA: &str = "
    CREATE TABLE `User` (`id` INTEGER NOT NULL AUTO_INCREMENT, `email` VARCHAR(191) NOT NULL, `name` VARCHAR(191) NULL,
      UNIQUE INDEX `User_email_key`(`email`), PRIMARY KEY (`id`)) DEFAULT CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci;
    CREATE TABLE `Post` (`id` INTEGER NOT NULL AUTO_INCREMENT, `title` VARCHAR(191) NOT NULL, `authorId` INTEGER NOT NULL,
      PRIMARY KEY (`id`)) DEFAULT CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci;
    CREATE TABLE `Comment` (`id` INTEGER NOT NULL AUTO_INCREMENT, `body` TEXT NOT NULL, `postId` INTEGER NOT NULL, `editorId` INTEGER NULL,
      PRIMARY KEY (`id`)) DEFAULT CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci;
    CREATE TABLE `Tag` (`id` INTEGER NOT NULL AUTO_INCREMENT, `label` VARCHAR(191) NOT NULL, PRIMARY KEY (`id`));
    CREATE TABLE `_PostToTag` (`A` INTEGER NOT NULL, `B` INTEGER NOT NULL,
      UNIQUE INDEX `_PostToTag_AB_unique`(`A`, `B`), INDEX `_PostToTag_B_index`(`B`));
    ALTER TABLE `Comment` ADD CONSTRAINT `Comment_postId_fkey` FOREIGN KEY (`postId`) REFERENCES `Post`(`id`) ON DELETE CASCADE ON UPDATE CASCADE;
    ALTER TABLE `Comment` ADD CONSTRAINT `Comment_editorId_fkey` FOREIGN KEY (`editorId`) REFERENCES `User`(`id`) ON DELETE SET NULL ON UPDATE CASCADE;
    ALTER TABLE `Post` ADD CONSTRAINT `Post_authorId_fkey` FOREIGN KEY (`authorId`) REFERENCES `User`(`id`) ON DELETE CASCADE ON UPDATE CASCADE;
    ALTER TABLE `_PostToTag` ADD CONSTRAINT `_PostToTag_A_fkey` FOREIGN KEY (`A`) REFERENCES `Post`(`id`) ON DELETE CASCADE ON UPDATE CASCADE;
    ALTER TABLE `_PostToTag` ADD CONSTRAINT `_PostToTag_B_fkey` FOREIGN KEY (`B`) REFERENCES `Tag`(`id`) ON DELETE CASCADE ON UPDATE CASCADE;
";

fn prisma_data(d: &mut Db) {
    ok(d, "INSERT INTO `User` (`email`, `name`) VALUES ('ann@x.test', 'Ann'), ('bo@x.test', 'Bo')");
    ok(d, "INSERT INTO `Post` (`title`, `authorId`) VALUES ('hello', 1), ('again', 2)");
    ok(d, "INSERT INTO `Comment` (`body`, `postId`, `editorId`) VALUES ('nice', 1, 2), ('mine', 2, NULL)");
    ok(d, "INSERT INTO `Tag` (`label`) VALUES ('news'), ('misc')");
    ok(d, "INSERT INTO `_PostToTag` (`A`, `B`) VALUES (1, 1), (1, 2), (2, 1)");
}

#[test]
fn an_orm_schema_with_its_own_key_names_loads_and_keeps_its_rules() {
    let mut d = db();
    ok(&mut d, PRISMA);
    // The keys became links under the app's names; the table order in the
    // migration (Comment's key before Post's) doesn't matter.
    assert_eq!(d.table("post").unwrap().parent.as_deref(), Some("user"));
    assert_eq!(d.table("post").unwrap().owner_name.as_deref(), Some("authorid"));
    assert_eq!(d.table("comment").unwrap().parent.as_deref(), Some("post"));
    // Columns are in the order declared, the owner's owner, which the engine adds, last.
    assert_eq!(fields(&mut d, "comment"), ["id", "body", "postId", "editorId", "user_id"]);
    // Two keys that cascade: A is the owner, B a key on an ordinary column.
    assert_eq!(d.table("_posttotag").unwrap().parent.as_deref(), Some("post"));
    assert!(d.table("_posttotag").unwrap().also.is_empty());
    assert_eq!(d.table("_posttotag").unwrap().keys.len(), 1);

    prisma_data(&mut d);
    assert_eq!(
        rows(&mut d, "SELECT p.title, u.name, COUNT(*) FROM `Post` p JOIN `User` u ON u.id = p.authorId JOIN `_PostToTag` pt ON pt.A = p.id GROUP BY p.title, u.name ORDER BY p.title"),
        ["again|Bo|1", "hello|Ann|2"]
    );
    assert!(no(&mut d, "INSERT INTO `Post` (`title`, `authorId`) VALUES ('x', 9)").contains("no user with id 9"));
    assert!(no(&mut d, "INSERT INTO `Post` (`title`) VALUES ('x')").contains("give authorid"));
    assert!(no(&mut d, "INSERT INTO `_PostToTag` (`A`, `B`) VALUES (1, 1)").contains("unique"));
    // A key that can't be a link (it allows NULL) is on an ordinary column, and holds too.
    assert!(no(&mut d, "INSERT INTO `Comment` (`body`, `postId`, `editorId`) VALUES ('ghost', 1, 99)").contains("no user with id 99"));
    assert!(rows(&mut d, "DESCRIBE `comment`").iter().any(|r| r.starts_with("editorId|INT|YES|NULL|foreign key to user, NULL when it is deleted")));
    // The second cascade cascades: a deleted tag takes its rows here.
    ok(&mut d, "BEGIN; DELETE FROM `Tag` WHERE id = 2");
    assert_eq!(rows(&mut d, "SELECT A, B FROM `_PostToTag` ORDER BY id"), ["1|1", "2|1"]);
    ok(&mut d, "ROLLBACK");
    assert_eq!(rows(&mut d, "SELECT COUNT(*) FROM `_PostToTag`"), ["3"]);
    // Deleting a comment's editor leaves the comment, with no editor.
    ok(&mut d, "BEGIN; DELETE FROM `User` WHERE id = 2");
    assert_eq!(rows(&mut d, "SELECT body, editorId FROM `Comment`"), ["nice|NULL"]);
    ok(&mut d, "ROLLBACK");
    // Deleting a user takes their posts, the posts' comments and tag rows.
    ok(&mut d, "DELETE FROM `User` WHERE id = 1");
    assert_eq!(rows(&mut d, "SELECT title FROM `Post`"), ["again"]);
    assert_eq!(rows(&mut d, "SELECT body FROM `Comment`"), ["mine"]);
    assert_eq!(rows(&mut d, "SELECT A, B FROM `_PostToTag`"), ["2|1"]);
    ok(&mut d, "DELETE FROM `Tag` WHERE id = 2");
    // SHOW CREATE TABLE says the names, and reads back the same.
    let ddl = beenga_engine::port::create_text(d.table("_posttotag").unwrap(), &d.index_defs("_posttotag"));
    assert!(ddl.starts_with("CREATE TABLE `_posttotag` IN `post` AS `A` CONSTRAINT `_PostToTag_A_fkey` (\n  `B` INT NOT NULL,\n") && ddl.contains("CONSTRAINT `_PostToTag_B_fkey` FOREIGN KEY (`B`) REFERENCES `tag` (`id`) ON DELETE CASCADE ON UPDATE CASCADE PLAIN"), "{ddl}");
    let mut e = db();
    ok(&mut e, "CREATE TABLE user (n INT); CREATE TABLE post IN user AS authorid (t INT); CREATE TABLE tag (l TEXT)");
    ok(&mut e, &ddl);
    assert_eq!(e.table("_posttotag"), d.table("_posttotag").map(|t| { let mut t = t.clone(); t.tag = e.table("_posttotag").unwrap().tag; t }).as_ref());
}

#[test]
fn link_names_come_back_after_a_restart_and_a_checkpoint() {
    let dir = std::env::temp_dir().join(format!("beenga-links-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let log = dir.join("db.log");
    let open = || Db::open_paged(Paging::new(dir.join("db.pages")), |_| Ok(Box::new(Disk::open(&log, Flush::Never)?))).unwrap().0;
    let snapshot = |d: &mut Db| -> Vec<String> {
        let mut out = Vec::new();
        for t in ["user", "post", "comment", "tag", "_posttotag"] {
            out.push(format!("{:?}", d.table(t)));
            out.extend(rows(d, &format!("SELECT * FROM `{t}` ORDER BY id")));
        }
        out
    };
    let mut d = open();
    ok(&mut d, PRISMA);
    prisma_data(&mut d);
    let before = snapshot(&mut d);
    drop(d);
    // From the log.
    let mut d = open();
    assert_eq!(snapshot(&mut d), before);
    ok(&mut d, "CHECKPOINT");
    drop(d);
    // From the page file.
    let mut d = open();
    assert_eq!(snapshot(&mut d), before);
    ok(&mut d, "INSERT INTO `Post` (`title`, `authorId`) VALUES ('later', 2)");
    assert_eq!(rows(&mut d, "SELECT authorId FROM `Post` WHERE title = 'later'"), ["2"]);
    drop(d);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn keys_written_in_create_table_take_names_and_fall_back_to_plain_columns() {
    let mut d = db();
    ok(&mut d, "CREATE TABLE users (id INT AUTO_INCREMENT PRIMARY KEY, name TEXT)");
    // Two keys to the same table: the first is a link, the second a plain column.
    ok(&mut d, "CREATE TABLE messages (id INT AUTO_INCREMENT PRIMARY KEY, sender_id INT NOT NULL, receiver_id INT NOT NULL, body TEXT,
                FOREIGN KEY (sender_id) REFERENCES users(id), FOREIGN KEY (receiver_id) REFERENCES users(id))");
    assert_eq!(d.table("messages").unwrap().also, ["users"]);
    assert_eq!(fields(&mut d, "messages"), ["id", "sender_id", "receiver_id", "body"]);
    // A key to its own table (a tree) is a plain column.
    ok(&mut d, "CREATE TABLE category (id INT AUTO_INCREMENT PRIMARY KEY, name TEXT, parent_id INT NULL REFERENCES category(id))");
    assert!(d.table("category").unwrap().parent.is_none());
    // A key to a table not made yet, as a dump with checks off sends it, is a plain column.
    ok(&mut d, "CREATE TABLE early (id INT AUTO_INCREMENT PRIMARY KEY, later_id INT NOT NULL REFERENCES later(id))");
    assert!(d.table("early").unwrap().also.is_empty());
    // The engine's own way says the names with AS.
    ok(&mut d, "CREATE TABLE post IN users AS author_id ALSO category AS cat (title TEXT)");
    assert_eq!(fields(&mut d, "post"), ["id", "author_id", "cat", "title"]);
    ok(&mut d, "INSERT INTO users (name) VALUES ('a'); INSERT INTO category (name) VALUES ('c'); INSERT INTO post (author_id, cat, title) VALUES (1, 1, 't')");
    assert!(no(&mut d, "DELETE FROM category WHERE id = 1").contains("link to it"));
    // Renaming the owner keeps a named link's name.
    ok(&mut d, "RENAME TABLE users TO people");
    assert_eq!(fields(&mut d, "post"), ["id", "author_id", "cat", "title"]);
    assert_eq!(rows(&mut d, "SELECT p.title FROM post p JOIN people u ON u.id = p.author_id"), ["t"]);
}

#[test]
fn adding_a_key_to_a_table_with_rows_keeps_it_a_plain_column() {
    let mut d = db();
    ok(&mut d, "CREATE TABLE users (id INT AUTO_INCREMENT PRIMARY KEY, name TEXT); CREATE TABLE posts (id INT AUTO_INCREMENT PRIMARY KEY, user_id INT NOT NULL, title TEXT)");
    ok(&mut d, "INSERT INTO users (name) VALUES ('a'); INSERT INTO posts (user_id, title) VALUES (1, 't')");
    ok(&mut d, "ALTER TABLE posts ADD CONSTRAINT fk_user FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE");
    assert!(d.table("posts").unwrap().parent.is_none());
    assert_eq!(rows(&mut d, "SELECT user_id, title FROM posts"), ["1|t"]);
    assert!(d.index_defs("posts").iter().any(|(n, c, _)| n == "fk_user" && c == &["user_id"]));
    // ADD PRIMARY KEY (id) is the id already; another is a unique index.
    ok(&mut d, "ALTER TABLE posts ADD PRIMARY KEY (id)");
    ok(&mut d, "ALTER TABLE users ADD PRIMARY KEY (name)");
    assert!(no(&mut d, "INSERT INTO users (name) VALUES ('a')").contains("unique"));
    // An empty table takes it as a link, and a refused one changes nothing.
    ok(&mut d, "CREATE TABLE likes (id INT AUTO_INCREMENT PRIMARY KEY, post_ref INT NOT NULL, n INT)");
    ok(&mut d, "ALTER TABLE likes ADD FOREIGN KEY (post_ref) REFERENCES posts(id)");
    assert_eq!(d.table("likes").unwrap().also, ["posts"]);
    assert!(no(&mut d, "ALTER TABLE likes ADD FOREIGN KEY (nope) REFERENCES posts(id)").contains("no column nope"));
    assert_eq!(d.table("likes").unwrap().also, ["posts"]);
}

fn heads(d: &mut Db, s: &str) -> Vec<String> {
    match ok(d, s) {
        Output::Rows { columns, .. } => columns.into_iter().map(|c| c.name).collect(),
        o => panic!("{o:?}"),
    }
}

/// Names match whatever their capitals, and are shown as they were declared.
#[test]
fn names_are_shown_as_they_were_declared() {
    let mut d = db();
    ok(&mut d, PRISMA);
    prisma_data(&mut d);
    assert_eq!(heads(&mut d, "SELECT * FROM post"), ["id", "title", "authorId"]);
    assert_eq!(heads(&mut d, "SELECT p.*, c.* FROM Post p JOIN Comment c ON c.POSTID = p.id"), ["id", "title", "authorId", "id", "body", "postId", "editorId", "user_id"]);
    assert_eq!(fields(&mut d, "comment"), ["id", "body", "postId", "editorId", "user_id"]);
    // Through a query in FROM: as that query wrote it, or as declared for *.
    assert_eq!(heads(&mut d, "SELECT * FROM (SELECT AUTHORID, title AS `postTitle` FROM post) x"), ["AUTHORID", "postTitle"]);
    assert_eq!(heads(&mut d, "SELECT * FROM (SELECT * FROM post) x UNION SELECT 1, 'x', 1"), ["id", "title", "authorId"]);
    assert_eq!(heads(&mut d, "SELECT AuthorID, x.authorid FROM post x"), ["AuthorID", "authorid"]);
    // SHOW INDEX, SHOW CREATE TABLE; a table made from that is the same.
    assert!(rows(&mut d, "SHOW INDEX FROM comment").iter().any(|r| r.contains("|editorId|")));
    let ddl = beenga_engine::port::create_text(d.table("post").unwrap(), &d.index_defs("post"));
    assert!(ddl.contains("IN `user` AS `authorId` CONSTRAINT `Post_authorId_fkey`"), "{ddl}");
    let mut e = db();
    ok(&mut e, PRISMA.split("CREATE TABLE `Post`").next().unwrap());
    ok(&mut e, &ddl);
    assert_eq!(heads(&mut e, "SELECT * FROM post"), ["id", "title", "authorId"]);
    assert_eq!(e.table("post").unwrap().fks, d.table("post").unwrap().fks);

    // ALTER takes the names it writes, as MySQL does, and keeps the others.
    ok(&mut d, "ALTER TABLE comment ADD COLUMN `lastSeen` DATE");
    ok(&mut d, "ALTER TABLE comment RENAME COLUMN editorid TO `reviewerId`");
    ok(&mut d, "ALTER TABLE comment MODIFY BODY TEXT NOT NULL");
    assert_eq!(heads(&mut d, "SELECT * FROM comment"), ["id", "BODY", "postId", "reviewerId", "lastSeen", "user_id"]);
    ok(&mut d, "ALTER TABLE comment RENAME COLUMN body TO bodyText");
    ok(&mut d, "ALTER TABLE comment RENAME COLUMN bodytext TO BodyText");
    assert!(no(&mut d, "ALTER TABLE comment RENAME COLUMN bodytext TO LASTSEEN").contains("already has"));
    let want = ["id", "BodyText", "postId", "reviewerId", "lastSeen", "user_id"];
    assert_eq!(heads(&mut d, "SELECT * FROM comment"), want);
    // The same after a restart.
    let mut d = Db::open_on(d.into_medium().unwrap()).unwrap().0;
    assert_eq!(heads(&mut d, "SELECT * FROM comment"), want);
    assert_eq!(rows(&mut d, "SELECT * FROM comment WHERE reviewerID = 2"), ["1|nice|1|2|NULL|1"]);
    // A type or keyword in capitals isn't taken for a column's name.
    ok(&mut d, "CREATE TABLE w (a TEXT, text INT, date DATE NOT NULL)");
    assert_eq!(heads(&mut d, "SELECT * FROM w"), ["id", "a", "text", "date"]);
}

#[test]
fn foreign_keys_and_other_constraints_are_dropped_by_name() {
    let mut d = db();
    ok(&mut d, PRISMA);
    // Prisma changes what a key does by dropping it and adding it again.
    ok(&mut d, "ALTER TABLE `Comment` DROP FOREIGN KEY `Comment_postId_fkey`");
    assert!(d.table("comment").unwrap().parent.is_none());
    assert_eq!(fields(&mut d, "comment"), ["id", "body", "postId", "editorId"]);
    ok(&mut d, "INSERT INTO comment (postid, body) VALUES (99, 'no such post')");
    ok(&mut d, "DELETE FROM comment");
    ok(&mut d, "ALTER TABLE `Comment` ADD CONSTRAINT `Comment_postId_fkey` FOREIGN KEY (`postId`) REFERENCES `Post`(`id`) ON DELETE CASCADE");
    assert_eq!(d.table("comment").unwrap().parent.as_deref(), Some("post"));
    assert_eq!(heads(&mut d, "SELECT * FROM comment"), ["id", "body", "postId", "editorId", "user_id"]);
    // An ALSO link, dropped by the name MySQL gives one that has none.
    ok(&mut d, "CREATE TABLE pick IN user ALSO tag (n INT)");
    ok(&mut d, "ALTER TABLE pick DROP CONSTRAINT pick_ibfk_2, ADD COLUMN m INT");
    assert!(d.table("pick").unwrap().also.is_empty());
    assert_eq!(fields(&mut d, "pick"), ["id", "user_id", "tag_id", "n", "m"]);
    // One kept as a plain column goes even with rows, with its note.
    prisma_data(&mut d);
    assert!(rows(&mut d, "DESCRIBE comment").iter().any(|r| r.contains("foreign key to user, NULL")));
    ok(&mut d, "ALTER TABLE comment DROP FOREIGN KEY comment_editorid_fkey");
    assert!(!rows(&mut d, "DESCRIBE comment").iter().any(|r| r.contains("foreign key to user")));
    ok(&mut d, "UPDATE comment SET editorId = 99 WHERE id = 1");
    assert!(no(&mut d, "ALTER TABLE comment DROP FOREIGN KEY comment_editorid_fkey").contains("no foreign key named"));
    // A link with rows says why it stays.
    assert!(no(&mut d, "ALTER TABLE comment DROP FOREIGN KEY Comment_postId_fkey").contains("only while comment and the tables below it are empty"));
    assert!(no(&mut d, "ALTER TABLE post DROP FOREIGN KEY Post_authorId_fkey").contains("only while"));
    // CHECKs and unique indexes, by DROP CONSTRAINT.
    ok(&mut d, "CREATE TABLE c (n INT, m INT, CONSTRAINT small CHECK (n < 9), CONSTRAINT once UNIQUE (m))");
    assert!(no(&mut d, "INSERT INTO c (n, m) VALUES (10, 1)").contains("small"));
    assert!(no(&mut d, "ALTER TABLE c DROP FOREIGN KEY small").contains("no foreign key"));
    ok(&mut d, "ALTER TABLE c DROP CHECK small, DROP CONSTRAINT once");
    ok(&mut d, "INSERT INTO c (n, m) VALUES (10, 1), (10, 1)");
    assert!(no(&mut d, "CREATE TABLE z (a INT NOT NULL, b INT NOT NULL, CONSTRAINT k FOREIGN KEY (a) REFERENCES c(id), CONSTRAINT K FOREIGN KEY (b) REFERENCES tag(id))").contains("two foreign keys"));
    // The names and what was dropped hold after a restart.
    let mut d = Db::open_on(d.into_medium().unwrap()).unwrap().0;
    assert!(no(&mut d, "ALTER TABLE comment DROP FOREIGN KEY Comment_postId_fkey").contains("only while"));
    assert_eq!(d.table("pick").unwrap().also.len(), 0);
}
