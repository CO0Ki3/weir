export async function up(knex) {
  await knex.schema.createTable("users", (t) => {
    t.increments();
    t.string("email", 100).notNullable().unique();
  });
  await knex.schema.createTable("orders", (t) => {
    t.increments();
    t.integer("user_id").unsigned().notNullable().references("users.id");
    t.string("status", 20).notNullable();
    t.timestamp("created_at").notNullable();
    t.index(["user_id", "created_at"], "idx_user_created");
  });
}
export async function down() {}
