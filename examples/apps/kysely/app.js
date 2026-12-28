// Stands in for the test suite of an application. Usage: npm start -- url base|branch
import { Kysely, MysqlDialect, PostgresDialect, sql } from "kysely";
import { Migrator } from "kysely/migration";
import { createPool } from "mysql2";
import pg from "pg";

const [url, side] = process.argv.slice(2);
const mysql = url.startsWith("mysql");
const db = new Kysely({
  dialect: mysql ? new MysqlDialect({ pool: createPool(url) }) : new PostgresDialect({ pool: new pg.Pool({ connectionString: url }) }),
});

const id = (c) => (mysql ? c.primaryKey().autoIncrement() : c.primaryKey());
const key = mysql ? "integer" : "serial";
const migrations = {
  "1_tables": {
    async up(db) {
      await db.schema.createTable("users").addColumn("id", key, id)
        .addColumn("email", "varchar(100)", (c) => c.notNull().unique()).execute();
      await db.schema.createTable("orders").addColumn("id", key, id)
        .addColumn("user_id", "integer", (c) => c.notNull())
        .addColumn("status", "varchar(20)", (c) => c.notNull())
        .addColumn("created_at", mysql ? "datetime" : "timestamptz", (c) => c.notNull())
        .addForeignKeyConstraint("orders_user", ["user_id"], "users", ["id"]).execute();
      await db.schema.createIndex("idx_user_created").on("orders").columns(["user_id", "created_at"]).execute();
    },
  },
  "2_shorten_index": {
    async up(db) {
      await db.schema.createIndex("idx_user").on("orders").column("user_id").execute();
      const drop = db.schema.dropIndex("idx_user_created");
      await (mysql ? drop.on("orders") : drop).execute();
    },
  },
};
if (side === "base") delete migrations["2_shorten_index"];
const { error } = await new Migrator({ db, provider: { getMigrations: async () => migrations } }).migrateToLatest();
if (error) throw error;

const email = "a@example.com";
await db.insertInto("users").values({ email }).execute();
const user = await db.selectFrom("users").selectAll().where("email", "=", email).executeTakeFirstOrThrow();
const upsert = db.insertInto("users").values({ email });
await (mysql ? upsert.onDuplicateKeyUpdate({ email }) : upsert.onConflict((c) => c.column("email").doUpdateSet({ email }))).execute();
await db.insertInto("orders").values([1, 2].map(() => ({ user_id: user.id, status: "PAID", created_at: new Date() }))).execute();
await db.selectFrom("orders").selectAll().where("user_id", "=", user.id).orderBy("created_at", "desc").limit(20).execute();
await db.selectFrom("orders").innerJoin("users", "users.id", "orders.user_id").select("orders.id")
  .where("users.email", "=", email).where("orders.status", "=", "PAID").execute();
await db.selectFrom("orders").selectAll().where("id", "in", [1, 2, 3]).execute();
// The latest order of each user.
await db.with("ranked", (db) => db.selectFrom("orders").where("user_id", "=", user.id)
  .select(["id", "user_id", sql`row_number() over (partition by user_id order by id desc)`.as("n")]))
  .selectFrom("ranked").select("id").where("n", "=", 1).execute();
await db.updateTable("orders").set({ status: "SHIPPED" }).where("id", "=", 1).execute();
await db.deleteFrom("orders").where("id", "=", 2).execute();
if (side === "branch") await db.selectFrom("orders").select((e) => e.fn.countAll().as("n")).where("status", "like", "%AI%").execute();
await db.destroy();
