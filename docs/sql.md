# SQL in BeengaDB

Most of it is MySQL's. This page has what is different and what is added.

## Owners

```sql
CREATE TABLE customers (name VARCHAR(60) NOT NULL);
CREATE TABLE orders IN customers (status VARCHAR(20) NOT NULL DEFAULT 'open');
CREATE TABLE post_tags IN posts ALSO tags ();        -- also belongs to a tag, which can't be deleted while used
CREATE TABLE posts2 IN users AS author_id (title TEXT);   -- the link's column gets your name
```

- Every table has an `id` that counts up. An `id` column you declare yourself that isn't a whole number, a UUID say, is yours, and rows can't be stored under it.
- `IN customers` gives the table a `customers_id`. A table further down gets the ids of all its owners, so `lines` has `orders_id` and `customers_id`. The engine fills in the higher ones.
- Deleting an owner deletes what it owns.

**From MySQL's own syntax:** a `FOREIGN KEY` of one `NOT NULL` column to another table's `id` becomes a link. The first with `ON DELETE CASCADE` is the owner; one that restricts is `ALSO`. Other foreign keys are kept on ordinary columns and enforced: nullable ones, `SET NULL`, trees, and keys to any column with a unique index. Keys of several columns, keys to a column with no unique index, and `SET DEFAULT` are noted but **not enforced**.

## Kept totals

`SUM` and `COUNT` of a table's columns are kept for each owner at each level, and for the whole table. A query is answered from them when it filters and groups by owners only. `EXPLAIN` says so:

```sql
EXPLAIN SELECT SUM(amount), COUNT(*) FROM lines WHERE customers_id = 1;
-- kept totals of lines: no rows read
```

A filter on anything else reads rows, and so does a total over a join. To total something worked out from several columns, make it a column: `amount DECIMAL(12,2) AS (qty * price) STORED`.

## Top lists

```sql
CREATE TOP LIST best ON customers BY SUM(lines.amount);
SELECT customers_id, SUM(amount) FROM lines GROUP BY customers_id ORDER BY SUM(amount) DESC LIMIT 10;
```

Largest first only. `BY COUNT(lines.*)` works too, and `ON t IN w` keeps one list for each row of `w`. `SHOW TOP LISTS`, `DROP TOP LIST best`.

## Rules on totals

```sql
CREATE TABLE entries IN accounts (amount DECIMAL(12,2) NOT NULL,
  CONSTRAINT no_overdraft CHECK (SUM(amount) >= 0));
```

It holds for the rows under each row of the direct owner, at the end of each statement. A total of nothing is 0, so 0 has to pass.

## Huge updates

An `UPDATE` of more than 32 rows is kept as one rule, and no row is rewritten, when:

- it changes one table, and each `SET` gives a constant, or the column itself plus, minus or times a constant (times a whole number);
- `WHERE` is absent, or names an owner's id, compares number columns with constants, or joins these with `AND`. With no owner named, no index may start with one of the compared columns;
- the table has no worked-out columns and no `CHECK`, and the changed columns are in no unique index or foreign key.

Anything else is changed row by row, with the same result. An index on a changed column is brought up to date when a statement next needs it. After 64 rules over one place they are written into the rows, so reads stay quick.

## Transactions

Read committed. A plain read never waits for a change that isn't committed: it sees the row as it was. `SELECT ... FOR UPDATE` holds what it read. A statement that waits too long gets error 1205, and one in a deadlock gets 1213, as in MySQL. `COMMIT` can get them too, when several transactions add to the same row (`SET n = n + 1`), because additions don't wait for each other before that.

Set `autocommit` or use `BEGIN`. `ALTER TABLE` and the like commit first.

## Numbers and text

- `DECIMAL` sums and products are exact. Only `ROUND`, `CAST`, `AVG`, division and floating point columns round.
- A value that doesn't fit its column is refused. It is never cut short or changed.
- Text compares and sorts by its bytes. Use `LOWER(x)` on both sides to ignore case.
- `ROUND` of a floating point number that is just half way goes up: `ROUND(16.25, 1)` is 16.3 in a `DOUBLE` column, where MySQL gives 16.2. For `DECIMAL` both give 16.3.
- `UNSIGNED` limits what a column stores. A calculation with one can still give a negative number, where MySQL gives an error.
- `NOW()` is in UTC.

## Stored procedures

`CREATE PROCEDURE` with `IN`, `OUT` and `INOUT`, variables, `IF`, `CASE`, `WHILE`, `SELECT ... INTO`, and more than one result. Not there: cursors, handlers, `SIGNAL`, `LOOP`, `REPEAT`, `PREPARE`, functions. A procedure runs with the rights of whoever calls it.

## JSON

The `JSON` type, `->` and `->>`, and the usual functions to read, change, build and test it. Not there: `JSON_TABLE`, `JSON_SEARCH`, `JSON_OVERLAPS`, `JSON_PRETTY`, `MEMBER OF`. A JSON column can't be indexed; index a column worked out from it.

## Moving from MySQL

What an app written for MySQL may meet:

- **Text compares by its exact letters.** `'a' = 'A'` is false, where MySQL's usual settings say true. Table and column names match in any case.
- **Isolation is read committed.** `SET TRANSACTION ISOLATION LEVEL` is accepted and changes nothing, so an app that needs repeatable reads or serializable must not rely on it.
- **Not built:** `WITH`, views, triggers, events, `SAVEPOINT`, `RIGHT JOIN` (swap the tables and use `LEFT JOIN`), `REPLACE`, `LOAD DATA`, `REGEXP`, full-text search, `SUM() OVER`, partitions, joins between two databases.
- **No types** `BLOB`, `BINARY`, `VARBINARY`, `BIT`, `TIME`, `YEAR`, `SET` or spatial ones. `DECIMAL` goes to 38 digits.
