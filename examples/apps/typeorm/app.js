// Stands in for the test suite of an application. Usage: npm start -- url base|branch
import "reflect-metadata";
import { DataSource, EntitySchema, In, Like } from "typeorm";

const [url, side] = process.argv.slice(2);
const mysql = url.startsWith("mysql");
const id = mysql ? "int AUTO_INCREMENT PRIMARY KEY" : "SERIAL PRIMARY KEY";
const time = mysql ? "datetime" : "timestamptz";

const User = new EntitySchema({
  name: "User", tableName: "users",
  columns: { id: { type: Number, primary: true, generated: true }, email: { type: "varchar", length: 100, unique: true } },
  relations: { orders: { type: "one-to-many", target: "Order", inverseSide: "user" } },
});
const Order = new EntitySchema({
  name: "Order", tableName: "orders",
  columns: {
    id: { type: Number, primary: true, generated: true },
    status: { type: "varchar", length: 20 },
    createdAt: { type: time, name: "created_at" },
  },
  relations: { user: { type: "many-to-one", target: "User", joinColumn: { name: "user_id" }, inverseSide: "orders" } },
});

class Tables1700000000000 {
  async up(runner) {
    await runner.query(`CREATE TABLE users (id ${id}, email varchar(100) NOT NULL UNIQUE)`);
    await runner.query(`CREATE TABLE orders (id ${id}, user_id integer NOT NULL, status varchar(20) NOT NULL, created_at ${time} NOT NULL, FOREIGN KEY (user_id) REFERENCES users (id))`);
    await runner.query("CREATE INDEX idx_user_created ON orders (user_id, created_at)");
  }
  async down() {}
}
class ShortenIndex1700000000001 {
  async up(runner) {
    await runner.query("CREATE INDEX idx_user ON orders (user_id)");
    await runner.query(`DROP INDEX idx_user_created${mysql ? " ON orders" : ""}`);
  }
  async down() {}
}

const db = await new DataSource({
  type: mysql ? "mysql" : "postgres", url, entities: [User, Order],
  migrations: side === "branch" ? [Tables1700000000000, ShortenIndex1700000000001] : [Tables1700000000000],
}).initialize();
await db.runMigrations();

const users = db.getRepository(User);
const orders = db.getRepository(Order);
const user = await users.save({ email: "a@example.com" });
await orders.save([1, 2].map(() => ({ user, status: "PAID", createdAt: new Date() })));
await users.findOneBy({ email: "a@example.com" });
await orders.find({ where: { user: { id: user.id } }, order: { createdAt: "DESC" }, take: 20 });
// MySQL sorts the query above either way, since it ends with `id ASC`.
if (mysql) await orders.createQueryBuilder("o").where("o.user_id = :id", { id: user.id }).orderBy("o.created_at", "DESC").limit(20).getMany();
await users.find({ where: { id: user.id }, relations: { orders: true }, take: 10 });
await orders.findBy({ id: In([1, 2, 3]) });
await orders.update({ id: 1 }, { status: "SHIPPED" });
await orders.delete({ id: 2 });
if (side === "branch") await orders.countBy({ status: Like("%AI%") });
await db.destroy();
