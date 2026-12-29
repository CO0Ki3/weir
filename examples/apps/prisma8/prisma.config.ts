import { defineConfig } from "@prisma/orm-postgres/config";
import { definePrismaConfig } from "prisma/config";

// SIDE is base or branch.
const { SIDE, DATABASE_URL } = process.env;
export default definePrismaConfig({
  orm: defineConfig({
    contract: `./${SIDE}/contract.prisma`,
    migrations: { dir: `./${SIDE}/migrations` },
    db: { connection: DATABASE_URL! },
  }),
});
