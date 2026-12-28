"""Stands in for the test suite of an application. Usage: python app.py url base|branch"""
import sys
from urllib.parse import urlparse

import django
from django.conf import settings

url, side = urlparse(sys.argv[1]), sys.argv[2]
if url.scheme == "mysql":
    # In place of mysqlclient, which needs a compiler. Django checks the version.
    import pymysql
    pymysql.version_info = (2, 2, 8, "final", 0)
    pymysql.install_as_MySQLdb()
settings.configure(
    INSTALLED_APPS=["shop"],
    DATABASES={"default": {
        "ENGINE": f"django.db.backends.{url.scheme}", "NAME": url.path[1:],
        "USER": url.username, "HOST": url.hostname, "PORT": url.port,
    }},
    USE_TZ=True,
)
django.setup()

from django.core.management import call_command
from django.utils import timezone

from shop.models import Order, User

call_command("migrate", "shop", {"base": "0001", "branch": "0002"}[side], verbosity=0)

email = "a@example.com"
user = User.objects.create(email=email)
Order.objects.bulk_create([Order(user=user, status="PAID", created_at=timezone.now()) for _ in range(2)])
User.objects.update_or_create(email=email, defaults={"email": email})
User.objects.get(email=email)
list(Order.objects.filter(user=user).order_by("-created_at")[:20])
list(User.objects.filter(id=user.id).prefetch_related("orders"))
list(Order.objects.filter(user__email=email, status="PAID").select_related("user"))
list(Order.objects.filter(id__in=[1, 2, 3]))
Order.objects.filter(user=user).exists()
Order.objects.filter(id=1).update(status="SHIPPED")
Order.objects.filter(id=2).delete()
if side == "branch":
    Order.objects.filter(status__contains="AI").count()
