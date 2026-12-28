// Stands in for the test suite of an application. Usage: npm start -- url base|branch
import { execFileSync } from "node:child_process";

const [url, side] = process.argv.slice(2);
process.env.DATABASE_URL = url;
const schema = `${url.startsWith("mysql") ? "mysql/" : ""}${side}/schema.prisma`;
for (const args of [["generate"], ["migrate", "deploy"]]) {
  execFileSync("npx", ["prisma", ...args, "--schema", schema], { stdio: ["ignore", "ignore", "inherit"] });
}

const { PrismaClient } = await import("@prisma/client");
const { PrismaPg } = await import("@prisma/adapter-pg");
const { PrismaMariaDb } = await import("@prisma/adapter-mariadb");
const adapter = url.startsWith("mysql")
  ? new PrismaMariaDb(`${url.replace("mysql", "mariadb")}?allowPublicKeyRetrieval=true`)
  : new PrismaPg({ connectionString: url });
const db = new PrismaClient({ adapter });
const email = "a@example.com";
const user = await db.user.create({ data: { email } });
await db.user.upsert({ where: { email }, create: { email }, update: { email } });
await db.order.createMany({ data: [1, 2].map(() => ({ userId: user.id, status: "PAID", createdAt: new Date() })) });
await db.user.findUnique({ where: { email } });
await db.order.findMany({ where: { userId: user.id }, orderBy: { createdAt: "desc" }, take: 20 });
await db.user.findMany({ where: { id: user.id }, include: { orders: { take: 5 } } });
await db.order.findMany({ where: { user: { email }, status: "PAID" } });
await db.order.findMany({ where: { id: { in: [1, 2, 3] } } });
await db.order.update({ where: { id: 1 }, data: { status: "SHIPPED" } });
await db.order.delete({ where: { id: 2 } });
if (side === "branch") await db.order.count({ where: { status: { contains: "AI" } } });
await db.$disconnect();
