from django.db import models


class User(models.Model):
    email = models.CharField(max_length=100, unique=True)

    class Meta:
        db_table = "users"


class Order(models.Model):
    # The indexes below cover this column.
    user = models.ForeignKey(User, models.CASCADE, related_name="orders", db_index=False)
    status = models.CharField(max_length=20)
    created_at = models.DateTimeField()

    class Meta:
        db_table = "orders"
        indexes = [models.Index(fields=["user"], name="idx_user")]
