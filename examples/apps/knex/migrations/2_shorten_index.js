export async function up(knex) {
  await knex.schema.alterTable("orders", (t) => t.index("user_id", "idx_user"));
  await knex.schema.alterTable("orders", (t) => t.dropIndex([], "idx_user_created"));
}
export async function down() {}
