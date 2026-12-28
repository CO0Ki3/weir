// Stands in for the test suite of an application. Usage: npm start -- url base|branch
import knex from "knex";

const [url, side] = process.argv.slice(2);
const db = knex({
  client: url.startsWith("mysql") ? "mysql2" : "pg", connection: url,
  migrations: { directory: new URL("migrations", import.meta.url).pathname },
});
await db.migrate.up();
if (side === "branch") await db.migrate.up();

const email = "a@example.com";
await db("users").insert({ email });
const user = await db("users").where({ email }).first();
await db("users").insert({ email }).onConflict("email").merge();
await db("orders").insert([1, 2].map(() => ({ user_id: user.id, status: "PAID", created_at: new Date() })));
await db("orders").where({ user_id: user.id }).orderBy("created_at", "desc").limit(20);
await db("orders").join("users", "users.id", "orders.user_id").where({ "users.email": email, "orders.status": "PAID" }).select("orders.id");
await db("orders").whereIn("id", [1, 2, 3]);
await db("users").whereExists(db("orders").whereRaw("orders.user_id = users.id")).where("users.id", user.id);
await db("orders").where({ id: 1 }).update({ status: "SHIPPED" });
await db("orders").where({ id: 2 }).del();
if (side === "branch") await db("orders").where("status", "like", "%AI%").count();
await db.destroy();
