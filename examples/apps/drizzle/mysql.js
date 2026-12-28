// The same application as app.js, on MySQL or MariaDB.
import { and, count, desc, eq, inArray, like, relations } from "drizzle-orm";
import { drizzle } from "drizzle-orm/mysql2";
import { migrate } from "drizzle-orm/mysql2/migrator";
import { datetime, int, mysqlTable, varchar } from "drizzle-orm/mysql-core";

const [url, side] = process.argv.slice(2);

const users = mysqlTable("users", { id: int().primaryKey().autoincrement(), email: varchar({ length: 100 }).notNull().unique() });
const orders = mysqlTable("orders", {
  id: int().primaryKey().autoincrement(),
  userId: int("user_id").notNull().references(() => users.id),
  status: varchar({ length: 20 }).notNull(),
  createdAt: datetime("created_at").notNull(),
});
const usersRelations = relations(users, ({ many }) => ({ orders: many(orders) }));
const ordersRelations = relations(orders, ({ one }) => ({ user: one(users, { fields: [orders.userId], references: [users.id] }) }));

const db = drizzle(url, { schema: { users, orders, usersRelations, ordersRelations }, mode: "default" });
await migrate(db, { migrationsFolder: `mysql/${side}` });

const [user] = await db.insert(users).values({ email: "a@example.com" }).$returningId();
await db.insert(users).values({ email: "a@example.com" }).onDuplicateKeyUpdate({ set: { email: "a@example.com" } });
await db.insert(orders).values([1, 2].map(() => ({ userId: user.id, status: "PAID", createdAt: new Date() })));
await db.query.users.findFirst({ where: eq(users.email, "a@example.com") });
await db.select().from(orders).where(eq(orders.userId, user.id)).orderBy(desc(orders.createdAt)).limit(20);
await db.query.users.findMany({ where: eq(users.id, user.id), with: { orders: { limit: 5 } } });
await db.select({ id: orders.id }).from(orders).innerJoin(users, eq(users.id, orders.userId)).where(and(eq(users.email, "a@example.com"), eq(orders.status, "PAID")));
await db.select().from(orders).where(inArray(orders.id, [1, 2, 3]));
await db.update(orders).set({ status: "SHIPPED" }).where(eq(orders.id, 1));
await db.delete(orders).where(eq(orders.id, 2));
if (side === "branch") await db.select({ n: count() }).from(orders).where(like(orders.status, "%AI%"));
await db.$client.end();
