// The blog's tables, as Drizzle declares them. The SQL drizzle-kit makes
// from this is in drizzle/.
const { mysqlTable, serial, varchar, text, timestamp, bigint, json, primaryKey } = require('drizzle-orm/mysql-core');
const { relations } = require('drizzle-orm');

const users = mysqlTable('users', {
  id: serial('id').primaryKey(),
  name: varchar('name', { length: 100 }).notNull(),
  email: varchar('email', { length: 255 }).notNull().unique(),
  createdAt: timestamp('created_at').notNull().defaultNow(),
  settings: json('settings').notNull().default({}),
});

const posts = mysqlTable('posts', {
  id: serial('id').primaryKey(),
  authorId: bigint('author_id', { mode: 'number', unsigned: true }).notNull().references(() => users.id, { onDelete: 'cascade' }),
  title: varchar('title', { length: 200 }).notNull(),
  body: text('body'),
  createdAt: timestamp('created_at').notNull().defaultNow(),
  updatedAt: timestamp('updated_at').notNull().defaultNow().onUpdateNow(),
});

const tags = mysqlTable('tags', {
  id: serial('id').primaryKey(),
  label: varchar('label', { length: 50 }).notNull().unique(),
});

const postTags = mysqlTable('post_tags', {
  postId: bigint('post_id', { mode: 'number', unsigned: true }).notNull().references(() => posts.id, { onDelete: 'cascade' }),
  tagId: bigint('tag_id', { mode: 'number', unsigned: true }).notNull().references(() => tags.id, { onDelete: 'cascade' }),
}, (t) => ({ pk: primaryKey({ columns: [t.postId, t.tagId] }) }));

// What db.query needs to know to follow links between tables.
const usersRelations = relations(users, ({ many }) => ({ posts: many(posts) }));
const postsRelations = relations(posts, ({ one, many }) => ({
  author: one(users, { fields: [posts.authorId], references: [users.id] }),
  tags: many(postTags),
}));
const postTagsRelations = relations(postTags, ({ one }) => ({
  post: one(posts, { fields: [postTags.postId], references: [posts.id] }),
  tag: one(tags, { fields: [postTags.tagId], references: [tags.id] }),
}));

module.exports = { users, posts, tags, postTags, usersRelations, postsRelations, postTagsRelations };
