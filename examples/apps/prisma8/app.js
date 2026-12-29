// Stands in for the test suite of an application. Usage: npm start -- url base|branch
import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";

const [url, side] = process.argv.slice(2);
const env = { ...process.env, DATABASE_URL: url, SIDE: side, DO_NOT_TRACK: "1" };
for (const args of [["contract", "emit"], ["db", "migrate"]]) {
  execFileSync("npx", ["prisma", ...args, "--quiet"], { env, stdio: ["ignore", "ignore", "inherit"] });
}

const { default: postgres } = await import("@prisma/orm-postgres/runtime");
const { contractFromJson } = await import("@prisma/orm-postgres/static");
const contract = contractFromJson(JSON.parse(readFileSync(`${side}/contract.json`, "utf8")));
const db = postgres({ contract, url });
const { User, Order } = db.orm.public;
const email = "a@example.com";
const user = await User.create({ email });
await User.upsert({ create: { email }, update: { email }, conflictOn: ["email"] });
await Order.createAll([1, 2].map(() => ({ userId: user.id, status: "PAID", createdAt: new Date() })));
await User.first({ email });
await Order.where({ userId: user.id }).orderBy((o) => o.createdAt.desc()).limit(20).all();
await User.where({ id: user.id }).include("orders", (o) => o.limit(5)).all();
await Order.where((o) => o.user.some((u) => u.email.eq(email))).where({ status: "PAID" }).all();
await Order.where((o) => o.id.in([1, 2, 3])).all();
await Order.where({ id: 1 }).updateFirst({ status: "SHIPPED" });
await Order.where({ id: 2 }).deleteFirst();
if (side === "branch") await Order.where((o) => o.status.like("%AI%")).aggregate((a) => ({ n: a.count() }));
await db.close();
