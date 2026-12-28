import django.db.models.deletion
from django.db import migrations, models


class Migration(migrations.Migration):
    initial = True
    dependencies = []
    operations = [
        migrations.CreateModel(
            "User",
            [
                ("id", models.AutoField(primary_key=True, serialize=False)),
                ("email", models.CharField(max_length=100, unique=True)),
            ],
            options={"db_table": "users"},
        ),
        migrations.CreateModel(
            "Order",
            [
                ("id", models.AutoField(primary_key=True, serialize=False)),
                ("status", models.CharField(max_length=20)),
                ("created_at", models.DateTimeField()),
                ("user", models.ForeignKey("shop.user", django.db.models.deletion.CASCADE, related_name="orders", db_index=False)),
            ],
            options={"db_table": "orders"},
        ),
        migrations.AddIndex("order", models.Index(fields=["user", "created_at"], name="idx_user_created")),
    ]
