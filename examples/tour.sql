-- What BeengaDB adds to ordinary SQL, in a couple of minutes:
--   mysql -h 127.0.0.1 -P 4406 -u root --ssl-mode=DISABLED -vvv -t < examples/tour.sql

DROP DATABASE IF EXISTS tour;
CREATE DATABASE tour;
USE tour;

-- 1. Say who owns what. Orders are stored next to their customer, lines next to their order.
CREATE TABLE customers (name VARCHAR(60) NOT NULL);
CREATE TABLE orders IN customers (status VARCHAR(20) NOT NULL DEFAULT 'open');
CREATE TABLE lines IN orders (item VARCHAR(60) NOT NULL, qty INT NOT NULL, price DECIMAL(10,2) NOT NULL,
  amount DECIMAL(12,2) AS (qty * price) STORED);

INSERT INTO customers (name) VALUES ('Asha'), ('Ben'), ('Chen');
INSERT INTO orders (customers_id) VALUES (1), (1), (2), (3);
INSERT INTO lines (orders_id, item, qty, price) VALUES
  (1, 'tea', 2, 4.50), (1, 'cup', 4, 7.25), (2, 'pot', 1, 38.00), (3, 'tea', 10, 4.50), (4, 'cup', 1, 7.25);

-- 2. Totals for every owner are kept as rows change. Nothing is added up when you ask.
SELECT SUM(amount), COUNT(*) FROM lines WHERE customers_id = 1;
EXPLAIN SELECT SUM(amount), COUNT(*) FROM lines WHERE customers_id = 1;

-- 3. A leaderboard that is always in order.
CREATE TOP LIST best ON customers BY SUM(lines.amount);
SELECT customers_id, SUM(amount) AS spent FROM lines GROUP BY customers_id ORDER BY SUM(amount) DESC LIMIT 2;
EXPLAIN SELECT customers_id, SUM(amount) AS spent FROM lines GROUP BY customers_id ORDER BY SUM(amount) DESC LIMIT 2;

-- 4. A rule on a total. Two people spending the same money at once can't both get through.
CREATE TABLE accounts (name VARCHAR(60) NOT NULL);
CREATE TABLE entries IN accounts (amount DECIMAL(12,2) NOT NULL, CONSTRAINT no_overdraft CHECK (SUM(amount) >= 0));
INSERT INTO accounts (name) VALUES ('shop');
INSERT INTO entries (accounts_id, amount) VALUES (1, 100.00), (1, -30.00);
SELECT SUM(amount) FROM entries WHERE accounts_id = 1;

-- 5. Deleting an owner takes everything it owns.
DELETE FROM customers WHERE id = 1;
SELECT COUNT(*) FROM lines;

-- 6. A change to 100,000 rows, kept as one rule. Look at the time it takes, and the total right after.
CREATE TABLE digit (d INT NOT NULL);
INSERT INTO digit (d) VALUES (0), (1), (2), (3), (4), (5), (6), (7), (8), (9);
CREATE TABLE league (name VARCHAR(20) NOT NULL);
CREATE TABLE member IN league (points INT NOT NULL);
INSERT INTO league (name) VALUES ('north'), ('south');
INSERT INTO member (league_id, points)
  SELECT 1, a.d + b.d FROM digit a CROSS JOIN digit b CROSS JOIN digit c CROSS JOIN digit d CROSS JOIN digit e;
SELECT COUNT(*), SUM(points) FROM member WHERE league_id = 1;
UPDATE member SET points = points + 10 WHERE league_id = 1;
SELECT COUNT(*), SUM(points) FROM member WHERE league_id = 1;
BEGIN;
UPDATE member SET points = 0;
ROLLBACK;
SELECT SUM(points) FROM member;

-- 7. JSON is a real type, and a column can be worked out from it.
CREATE TABLE people (data JSON NOT NULL, city VARCHAR(30) AS (data->>'$.city') STORED, KEY by_city (city));
INSERT INTO people (data) VALUES ('{"name": "Asha", "city": "Pune", "tags": ["a", "b"]}'), ('{"name": "Ben", "city": "Oslo"}');
SELECT data->>'$.name' AS name, JSON_LENGTH(data, '$.tags') AS tags FROM people WHERE city = 'Pune';

-- 8. A procedure.
DELIMITER //
CREATE PROCEDURE add_order(IN who INT, IN what VARCHAR(60), IN n INT, IN each_price DECIMAL(10,2))
BEGIN
  INSERT INTO orders (customers_id) VALUES (who);
  INSERT INTO lines (orders_id, item, qty, price) VALUES (LAST_INSERT_ID(), what, n, each_price);
  SELECT SUM(amount) AS spent FROM lines WHERE customers_id = who;
END//
DELIMITER ;
CALL add_order(3, 'pot', 2, 38.00);

-- 9. With a model set up (docs/ask.md), try: ASK 'which customer spent the most?';

-- 10. The tables look like ordinary ones to any tool.
SHOW CREATE TABLE lines;
