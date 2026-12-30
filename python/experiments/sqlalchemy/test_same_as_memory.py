"""What SQLAlchemy does on a fork is what it does on `:memory:`.

Each scenario runs twice, on engines that differ in where their connection is
from and in nothing else, and what it returns has to be equal.

    pytest test_same_as_memory.py
"""

import sqlite3

import forklite
import pytest
import sqlalchemy as sa
from alembic.migration import MigrationContext
from alembic.operations import Operations
from forklite._stdlib import StdlibFork
from sqlalchemy import orm
from sqlalchemy.pool import StaticPool


class Base(orm.DeclarativeBase):
    pass


class User(Base):
    __tablename__ = "users"
    id: orm.Mapped[int] = orm.mapped_column(primary_key=True)
    name: orm.Mapped[str] = orm.mapped_column(sa.String(30), unique=True)
    posts: orm.Mapped[list["Post"]] = orm.relationship(back_populates="author", cascade="all")


class Post(Base):
    __tablename__ = "posts"
    id: orm.Mapped[int] = orm.mapped_column(primary_key=True)
    author_id: orm.Mapped[int] = orm.mapped_column(sa.ForeignKey("users.id"))
    title: orm.Mapped[str]
    author: orm.Mapped[User] = orm.relationship(back_populates="posts")


def names(session):
    return session.scalars(sa.select(User.name).order_by(User.id)).all()


def rows_through_the_orm(engine):
    with orm.Session(engine) as session:
        ada = User(name="Ada", posts=[Post(title="one"), Post(title="two")])
        session.add(ada)
        session.commit()
        first = ada.id, [post.id for post in ada.posts]
        session.add_all(User(name=f"u{n}") for n in range(50))
        session.commit()
        session.delete(ada)
        session.commit()
        left = session.scalar(sa.select(sa.func.count()).select_from(Post))
        return first, names(session), left


def many_rows_and_returning(engine):
    with engine.begin() as conn:
        done = conn.execute(sa.insert(User), [{"name": f"m{n}"} for n in range(300)])
        one = conn.execute(sa.insert(User).values(name="one"))
        back = conn.execute(sa.insert(User).returning(User.id), [{"name": "x"}, {"name": "y"}])
        gone = conn.execute(sa.delete(User).where(User.id <= 10))
        return done.rowcount, one.inserted_primary_key[0], back.scalars().all(), gone.rowcount


def a_rollback_and_an_error(engine):
    with orm.Session(engine) as session:
        session.add(User(name="kept"))
        session.commit()
        session.add(User(name="kept"))
        with pytest.raises(sa.exc.IntegrityError) as failed:
            session.commit()
        session.rollback()
        session.add(User(name="undone"))
        session.flush()
        session.rollback()
        return names(session), type(failed.value.orig), failed.value.orig.sqlite_errorname


def nested_transactions(engine):
    with orm.Session(engine) as session:
        session.add(User(name="outer"))
        with pytest.raises(sa.exc.IntegrityError), session.begin_nested():
            session.add(User(name="outer"))
            session.flush()
        with session.begin_nested():
            session.add(User(name="inner"))
            with session.begin_nested() as inmost:
                session.add(User(name="inmost"))
                session.flush()
                inmost.rollback()
        session.commit()
        return names(session)


def reflection(engine):
    looked = sa.inspect(engine)
    with engine.begin() as conn:
        conn.exec_driver_sql("CREATE VIEW shown AS SELECT name FROM users")
        conn.exec_driver_sql("CREATE INDEX by_title ON posts(title)")
    return [
        (
            table,
            [(column["name"], str(column["type"])) for column in looked.get_columns(table)],
            looked.get_pk_constraint(table),
            looked.get_foreign_keys(table),
            looked.get_unique_constraints(table),
            looked.get_indexes(table),
        )
        for table in looked.get_table_names()
    ], looked.get_view_names()


def a_migration(engine):
    with orm.Session(engine) as session:
        session.add(User(name="before"))
        session.commit()
    with engine.begin() as conn:
        operations = Operations(MigrationContext.configure(conn))
        operations.add_column("users", sa.Column("age", sa.Integer, server_default="7"))
        # On SQLite this makes the table again, copies the rows and renames it.
        with operations.batch_alter_table("users") as batch:
            batch.alter_column("name", new_column_name="full_name", nullable=True)
            batch.create_check_constraint("old_enough", "age > 1")
    with engine.connect() as conn:
        columns = [column["name"] for column in sa.inspect(engine).get_columns("users")]
        return columns, conn.exec_driver_sql("SELECT * FROM users").all()


def functions_of_python(engine):
    # `regexp` is one the dialect registers on each connection.
    with engine.begin() as conn:
        conn.connection.driver_connection.create_function("twice", 1, lambda text: text * 2)
        conn.execute(sa.insert(User), [{"name": "abc"}, {"name": "xyz"}])
        found = conn.scalars(sa.select(User.name).where(User.name.regexp_match("^a"))).all()
        return found, conn.scalars(sa.select(sa.func.twice(User.name))).all()


SCENARIOS = [
    rows_through_the_orm,
    many_rows_and_returning,
    a_rollback_and_an_error,
    nested_transactions,
    reflection,
    a_migration,
    functions_of_python,
]
OPTIONS = {
    "legacy": {},
    # The driver begins no transaction of its own, and SQLAlchemy's BEGIN is
    # one that is sent: the recipe of its documentation for savepoints.
    "begin-sent": {"isolation_level": None},
}


def engine_of(connect, options):
    engine = sa.create_engine(
        "sqlite://", creator=lambda: connect(**options), poolclass=StaticPool
    )
    if options:
        sa.event.listen(engine, "begin", lambda conn: conn.exec_driver_sql("BEGIN"))
    return engine


@pytest.mark.parametrize("options", OPTIONS.values(), ids=OPTIONS)
@pytest.mark.parametrize("scenario", SCENARIOS, ids=lambda scenario: scenario.__name__)
def test_a_scenario_ends_alike(scenario, options):
    stock = engine_of(lambda **given: sqlite3.connect(":memory:", **given), options)
    Base.metadata.create_all(stock)
    expected = scenario(stock)
    contents = list(stock.raw_connection().driver_connection.iterdump())
    stock.dispose()

    # The tables are in the base, and each test has a branch of it.
    made = StdlibFork(forklite.Database().head)
    engine = engine_of(made.connect, options)
    Base.metadata.create_all(engine)
    engine.dispose()
    base = made.snapshot()
    before = base.to_bytes()

    fork = StdlibFork(base)
    engine = engine_of(fork.connect, options)
    assert scenario(engine) == expected
    after = fork.snapshot()
    assert list(engine.raw_connection().driver_connection.iterdump()) == contents
    engine.dispose()

    # What was committed is a snapshot like any other, and the base is what it was.
    assert after.query("SELECT count(*) FROM users")
    assert not after.diff(base).is_empty
    with after.fork() as opened:
        assert opened.query("PRAGMA integrity_check") == [("ok",)]
    assert base.to_bytes() == before


def test_an_engine_that_is_disposed_opens_the_fork_again():
    fork = StdlibFork(forklite.Database().head)
    engine = engine_of(fork.connect, {})
    Base.metadata.create_all(engine)
    with orm.Session(engine) as session:
        session.add(User(name="stays"))
        session.commit()
    engine.dispose()
    with orm.Session(engine) as session:
        assert names(session) == ["stays"]
    engine.dispose()


def test_a_pool_that_opens_a_second_connection_is_refused():
    fork = StdlibFork(forklite.Database().head)
    engine = sa.create_engine("sqlite://", creator=fork.connect, poolclass=sa.QueuePool)
    with engine.connect(), pytest.raises(forklite.Error, match="one at a time"):
        engine.connect()
    engine.dispose()
