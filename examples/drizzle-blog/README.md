# A blog on Drizzle ORM, against BeengaDB

A small Node app: users, posts, tags and the table linking posts to tags,
declared with [Drizzle ORM](https://orm.drizzle.team) and run through
the `mysql2` driver. It applies its migration with Drizzle's migrator, then
inserts, reads, joins, follows relations (`db.query`), counts, updates, rolls back and deletes as an app does,
and checks every answer.

```
# a server to run it against (see the main README, "Try it with your app")
engine/target/release/beengad mydata 4406 --insecure
mysql -h 127.0.0.1 -P 4406 -u root --ssl-mode=DISABLED -e "CREATE DATABASE blog"

cd examples/drizzle-blog
npm install
BEENGA_URL=mysql://root@127.0.0.1:4406/blog npm start
```

It prints `ok` or `FAIL` for each check and ends with `all checks passed`
(exit 0), or with how many failed (exit 1). It can be run again and again.

- `schema.cjs`: the tables, as Drizzle declares them.
- `drizzle/`: the SQL drizzle-kit makes from that schema, written
  by hand in drizzle-kit's form: tables first, foreign keys added after with
  `ALTER TABLE`, and a later migration adding a JSON column. drizzle-kit
  itself wasn't run.
- `app.cjs`: the app and its checks.

On BeengaDB the foreign keys become links. `posts` is IN `users` under the
column `author_id`, and `post_tags` is IN `posts` with a key to `tags`. Deleting a
user takes their posts and the posts' tags, as `ON DELETE CASCADE` says.
Every table also gets an `id` made for it.
