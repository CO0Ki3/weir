from django.db import migrations, models


class Migration(migrations.Migration):
    dependencies = [("shop", "0001_tables")]
    operations = [
        migrations.AddIndex("order", models.Index(fields=["user"], name="idx_user")),
        migrations.RemoveIndex("order", "idx_user_created"),
    ]
