// A small blog on Drizzle ORM, against BeengaDB.
//   BEENGA_URL=mysql://root@127.0.0.1:4406/blog node app.cjs
// Applies the migration with Drizzle's migrator, then writes, reads,
// updates and deletes the way an app does, and checks every answer.
const mysql = require('mysql2/promise');
const { drizzle } = require('drizzle-orm/mysql2');
const { migrate } = require('drizzle-orm/mysql2/migrator');
const { eq, desc, sql, inArray } = require('drizzle-orm');
const schema = require('./schema.cjs');
const { users, posts, tags, postTags } = schema;

const url = process.env.BEENGA_URL || 'mysql://root@127.0.0.1:4406/blog';
let failed = 0;
function check(what, got, want) {
  const ok = JSON.stringify(got) === JSON.stringify(want);
  if (!ok) failed++;
  console.log(`${ok ? 'ok  ' : 'FAIL'} ${what}${ok ? '' : `\n     got  ${JSON.stringify(got)}\n     want ${JSON.stringify(want)}`}`);
}

(async () => {
  const pool = mysql.createPool({ uri: url, connectionLimit: 4 });
  const db = drizzle(pool, { schema, mode: 'default' });
  await migrate(db, { migrationsFolder: __dirname + '/drizzle' });
  // A second run of the migrator finds nothing to do.
  await migrate(db, { migrationsFolder: __dirname + '/drizzle' });
  console.log('ok   migrations applied');

  // Start from empty, so the app can be run again.
  await db.delete(users);
  await db.delete(tags);

  const [ann] = await db.insert(users).values({ name: 'Ann', email: 'ann@example.com' });
  const [bo] = await db.insert(users).values({ name: 'Bo', email: 'bo@example.com' });
  check('insert gives the new id', typeof ann.insertId === 'number' && bo.insertId > ann.insertId, true);

  let dup = null;
  try { await db.insert(users).values({ name: 'Ann again', email: 'ann@example.com' }); } catch (e) { dup = e.code; }
  check('a second user with the same email is refused', dup, 'ER_DUP_ENTRY');

  const [p1] = await db.insert(posts).values({ authorId: ann.insertId, title: 'Hello', body: 'First post' });
  await db.insert(posts).values([{ authorId: ann.insertId, title: 'Again' }, { authorId: bo.insertId, title: 'Bo writes' }]);
  await db.insert(tags).values([{ label: 'news' }, { label: 'misc' }]);
  const tagRows = await db.select().from(tags).orderBy(tags.label);
  check('tags read back in order', tagRows.map((t) => t.label), ['misc', 'news']);
  await db.insert(postTags).values(tagRows.map((t) => ({ postId: p1.insertId, tagId: t.id })));

  let orphan = null;
  try { await db.insert(posts).values({ authorId: 999999, title: 'Nobody' }); } catch (e) { orphan = e.message.includes('999999'); }
  check('a post by a user who isn\'t there is refused', orphan, true);

  const feed = await db
    .select({ title: posts.title, author: users.name })
    .from(posts)
    .innerJoin(users, eq(posts.authorId, users.id))
    .orderBy(desc(posts.id));
  check('posts joined to their authors, newest first', feed, [
    { title: 'Bo writes', author: 'Bo' },
    { title: 'Again', author: 'Ann' },
    { title: 'Hello', author: 'Ann' },
  ]);

  const counts = await db
    .select({ author: users.name, posts: sql`count(${posts.id})`.mapWith(Number) })
    .from(users)
    .leftJoin(posts, eq(posts.authorId, users.id))
    .groupBy(users.name)
    .orderBy(users.name);
  check('posts counted for each author', counts, [{ author: 'Ann', posts: 2 }, { author: 'Bo', posts: 1 }]);

  const tagged = await db
    .select({ label: tags.label })
    .from(postTags)
    .innerJoin(tags, eq(postTags.tagId, tags.id))
    .where(eq(postTags.postId, p1.insertId))
    .orderBy(tags.label);
  check('a post\'s tags through the table of links', tagged.map((t) => t.label), ['misc', 'news']);

  // Relational queries: one SQL statement each, with LATERAL joins and JSON.
  const nested = await db.query.users.findMany({
    columns: { name: true },
    orderBy: users.name,
    with: { posts: { columns: { title: true, body: true }, orderBy: posts.id, with: { tags: { columns: {}, with: { tag: { columns: { label: true } } } } } } },
  });
  for (const u of nested) for (const p of u.posts) p.tags = p.tags.map((t) => t.tag.label).sort();
  check('authors with their posts and the posts\' tags, in one query', nested, [
    { name: 'Ann', posts: [{ title: 'Hello', body: 'First post', tags: ['misc', 'news'] }, { title: 'Again', body: null, tags: [] }] },
    { name: 'Bo', posts: [{ title: 'Bo writes', body: null, tags: [] }] },
  ]);
  const first = await db.query.posts.findFirst({ where: eq(posts.id, p1.insertId), with: { author: true } });
  check('one post with its author', [first.title, first.createdAt instanceof Date, first.author.id, first.author.name, first.author.createdAt instanceof Date && !isNaN(first.author.createdAt)], ['Hello', true, ann.insertId, 'Ann', true]);
  const latest = await db.query.users.findMany({ columns: { name: true }, orderBy: users.id, with: { posts: { columns: { title: true }, orderBy: desc(posts.id), limit: 1 } } });
  check('each author with their newest post only', latest.map((u) => u.posts.map((p) => p.title)), [['Again'], ['Bo writes']]);

  // A JSON column, written as an object and searched by what's inside.
  await db.update(users).set({ settings: { theme: 'dark', langs: ['en', 'no'], size: 12 } }).where(eq(users.id, ann.insertId));
  const settings = await db.select({ name: users.name, settings: users.settings }).from(users).orderBy(users.id);
  check('a JSON column gives objects back', settings, [{ name: 'Ann', settings: { size: 12, langs: ['en', 'no'], theme: 'dark' } }, { name: 'Bo', settings: {} }]);
  const dark = await db.select({ name: users.name }).from(users).where(sql`${users.settings}->>'$.theme' = ${'dark'} and json_contains(${users.settings}, ${'"no"'}, '$.langs') and ${users.settings}->'$.size' > ${9}`);
  check('rows found by what is in their JSON', dark, [{ name: 'Ann' }]);
  const viaPost = await db.query.posts.findFirst({ where: eq(posts.id, p1.insertId), columns: { title: true }, with: { author: { columns: { settings: true } } } });
  check('a JSON column inside a relation', viaPost.author.settings.langs, ['en', 'no']);

  const [before] = await db.select({ createdAt: posts.createdAt, updatedAt: posts.updatedAt }).from(posts).where(eq(posts.id, p1.insertId));
  check('times set by the database come back as dates', before.createdAt instanceof Date && before.updatedAt instanceof Date, true);
  await db.update(posts).set({ updatedAt: new Date('2020-01-01T00:00:00Z') }).where(eq(posts.id, p1.insertId));
  await db.update(posts).set({ title: 'Hello, world' }).where(eq(posts.id, p1.insertId));
  const [after] = await db.select().from(posts).where(eq(posts.id, p1.insertId));
  check('an update sets updated_at', [after.title, after.updatedAt.getUTCFullYear() > 2020], ['Hello, world', true]);

  // A transaction that fails part way leaves nothing behind.
  try {
    await db.transaction(async (tx) => {
      await tx.insert(posts).values({ authorId: bo.insertId, title: 'Half done' });
      await tx.insert(users).values({ name: 'Dup', email: 'bo@example.com' });
    });
  } catch (e) { /* refused, as it should be */ }
  const half = await db.select().from(posts).where(eq(posts.title, 'Half done'));
  check('a failed transaction is rolled back', half.length, 0);

  // Deleting a user takes their posts and the posts' tags.
  await db.delete(users).where(eq(users.id, ann.insertId));
  const left = await db.select({ title: posts.title }).from(posts);
  const links = await db.select().from(postTags);
  check('deleting a user cascades to posts and tags', [left.map((p) => p.title), links.length], [['Bo writes'], 0]);

  const some = await db.select({ name: users.name }).from(users).where(inArray(users.id, [ann.insertId, bo.insertId]));
  check('IN with parameters', some.map((u) => u.name), ['Bo']);

  await pool.end();
  console.log(failed ? `${failed} FAILED` : 'all checks passed');
  process.exit(failed ? 1 : 0);
})().catch((e) => {
  console.error('ERROR', e.message, e.sql || '');
  process.exit(2);
});
