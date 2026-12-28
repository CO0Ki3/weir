"""Stands in for the test suite of an application. Usage: python app.py url base|branch"""
import json
import os
import sys
from datetime import datetime, timezone

from alembic import command
from alembic.config import Config
from sqlalchemy import DateTime, ForeignKey, Identity, String, create_engine, event, func, select, update
from sqlalchemy.dialects import mysql, postgresql, sqlite
from sqlalchemy.engine import Engine
from sqlalchemy.orm import DeclarativeBase, Mapped, Session, joinedload, mapped_column, relationship, selectinload

url, side = sys.argv[1].replace("postgresql://", "postgresql+psycopg://").replace("mysql://", "mysql+pymysql://"), sys.argv[2]
if url.startswith("oracle"):
    # The user is the schema, and the service comes last.
    url = url.replace("oracle://", "oracle+oracledb://").replace("@", ":weir@")
    url = url.rsplit("/", 1)[0] + "/?service_name=FREEPDB1"


if url.startswith("sqlite"):
    # SQLite has no log, so its driver writes one line of JSON per statement.
    @event.listens_for(Engine, "connect")
    def trace(connection, _):
        log = open(os.environ["WEIR_LOG"], "a", buffering=1)
        connection.set_trace_callback(lambda sql: print(json.dumps({"sql": sql}), file=log))


def upsert(email):
    if url.startswith("oracle"):
        return update(User).where(User.email == email).values(email=email)
    if url.startswith("mysql"):
        return mysql.insert(User).values(email=email).on_duplicate_key_update(email=email)
    insert = (sqlite if url.startswith("sqlite") else postgresql).insert
    return insert(User).values(email=email).on_conflict_do_update(index_elements=[User.email], set_={"email": email})


class Base(DeclarativeBase):
    pass


class User(Base):
    __tablename__ = "users"
    id: Mapped[int] = mapped_column(Identity(), primary_key=True)
    email: Mapped[str] = mapped_column(String(100), unique=True)
    orders: Mapped[list["Order"]] = relationship(back_populates="user")


class Order(Base):
    __tablename__ = "orders"
    id: Mapped[int] = mapped_column(Identity(), primary_key=True)
    user_id: Mapped[int] = mapped_column(ForeignKey("users.id"))
    status: Mapped[str] = mapped_column(String(20))
    created_at: Mapped[datetime] = mapped_column(DateTime(timezone=True))
    user: Mapped[User] = relationship(back_populates="orders")


config = Config()
config.set_main_option("script_location", ".")
config.set_main_option("sqlalchemy.url", url)
command.upgrade(config, {"base": "tables", "branch": "shorten_index"}[side])

now, email = datetime.now(timezone.utc), "a@example.com"
with Session(create_engine(url)) as db:
    user = User(email=email, orders=[Order(status="PAID", created_at=now) for _ in range(2)])
    db.add(user)
    db.commit()
    db.add_all([User(email=f"{name}@example.com") for name in "bcd"])
    db.commit()
    db.execute(upsert(email))
    db.scalars(select(User).where(User.email == email)).all()
    db.scalars(select(Order).where(Order.user_id == user.id).order_by(Order.created_at.desc()).limit(20)).all()
    db.scalars(select(User).where(User.id == user.id).options(selectinload(User.orders))).all()
    db.scalars(select(Order).join(Order.user).where(User.email == email).options(joinedload(Order.user))).all()
    db.scalars(select(Order).where(Order.id.in_([1, 2, 3]))).all()
    db.get(Order, 1).status = "SHIPPED"
    db.delete(db.get(Order, 2))
    db.commit()
    if side == "branch":
        # One more query for each user, where the other side has selectinload.
        for user in db.scalars(select(User)).all():
            len(user.orders)
        db.scalar(select(func.count()).select_from(Order).where(Order.status.contains("AI")))
