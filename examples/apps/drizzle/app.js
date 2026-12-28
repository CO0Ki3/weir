// Stands in for the test suite of an application. Usage: npm start -- url base|branch
import { and, count, desc, eq, inArray, like, relations } from "drizzle-orm";
import { drizzle } from "drizzle-orm/node-postgres";
import { migrate } from "drizzle-orm/node-postgres/migrator";
import { integer, pgTable, serial, timestamp, varchar } from "drizzle-orm/pg-core";

const [url, side] = process.argv.slice(2);
if (url.startsWith("mysql")) {
  await import("./mysql.js");
  process.exit();
}

const users = pgTable("users", { id: serial().primaryKey(), email: varchar({ length: 100 }).notNull().unique() });
const orders = pgTable("orders", {
  id: serial().primaryKey(),
  userId: integer("user_id").notNull().references(() => users.id),
  status: varchar({ length: 20 }).notNull(),
  createdAt: timestamp("created_at", { withTimezone: true }).notNull(),
});
const usersRelations = relations(users, ({ many }) => ({ orders: many(orders) }));
const ordersRelations = relations(orders, ({ one }) => ({ user: one(users, { fields: [orders.userId], references: [users.id] }) }));

const db = drizzle(url, { schema: { users, orders, usersRelations, ordersRelations } });
await migrate(db, { migrationsFolder: side });

const [user] = await db.insert(users).values({ email: "a@example.com" }).returning();
await db.insert(users).values({ email: "a@example.com" }).onConflictDoUpdate({ target: users.email, set: { email: "a@example.com" } });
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
