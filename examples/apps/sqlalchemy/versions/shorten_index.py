from alembic import op

revision, down_revision = "shorten_index", "tables"


def upgrade():
    op.create_index("idx_user", "orders", ["user_id"])
    op.drop_index("idx_user_created", "orders")
