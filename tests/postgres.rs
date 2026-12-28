use weir::catalog::Catalog;
use weir::diff::schema_changes;
use weir::map::Map;

/// Shortened output of `pg_dump --schema-only` from PostgreSQL 17.
const DUMP: &str = r#"
\restrict abc
SET client_encoding = 'UTF8';
SELECT pg_catalog.set_config('search_path', '', false);
CREATE SCHEMA shop;
ALTER SCHEMA shop OWNER TO postgres;
CREATE EXTENSION IF NOT EXISTS pg_trgm WITH SCHEMA public;
CREATE TYPE public.mood AS ENUM ('a', 'b');
CREATE FUNCTION shop.f() RETURNS trigger
    LANGUAGE plpgsql
    AS $$ begin new.total = 1; return new; end $$;
CREATE TABLE shop.events (
    id integer NOT NULL,
    at date NOT NULL
)
PARTITION BY RANGE (at);
CREATE TABLE shop.orders (
    id integer NOT NULL,
    user_id bigint NOT NULL,
    status text DEFAULT 'x'::text NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    deleted_at timestamp without time zone,
    CONSTRAINT orders_check CHECK ((id > (0)::numeric))
);
ALTER TABLE shop.orders OWNER TO postgres;
CREATE TABLE shop.users (
    id bigint NOT NULL,
    email text NOT NULL,
    "Nick" character varying(20) COLLATE pg_catalog."C",
    m public.mood DEFAULT 'a'::public.mood,
    tags text[],
    up text GENERATED ALWAYS AS (upper(email)) STORED
);
ALTER TABLE shop.users ALTER COLUMN id ADD GENERATED ALWAYS AS IDENTITY (
    SEQUENCE NAME shop.users_id_seq
    START WITH 1
    CACHE 1
);
CREATE VIEW shop.v AS SELECT id FROM shop.orders;
ALTER TABLE ONLY shop.orders ALTER COLUMN id SET DEFAULT nextval('shop.orders_id_seq'::regclass);
ALTER TABLE ONLY shop.orders ADD CONSTRAINT orders_pkey PRIMARY KEY (id);
ALTER TABLE ONLY shop.users ADD CONSTRAINT users_email_key UNIQUE (email);
ALTER TABLE ONLY shop.users ADD CONSTRAINT users_pkey PRIMARY KEY (id);
CREATE INDEX live ON shop.orders USING btree (status) WHERE (deleted_at IS NULL);
CREATE INDEX low ON shop.users USING btree (lower(email));
CREATE INDEX recent ON shop.orders USING btree (user_id, created_at DESC NULLS LAST) INCLUDE (status);
CREATE INDEX trg ON shop.users USING gin (email public.gin_trgm_ops);
ALTER TABLE ONLY shop.orders ADD CONSTRAINT orders_user_id_fkey FOREIGN KEY (user_id) REFERENCES shop.users(id) ON DELETE CASCADE;
CREATE TRIGGER tr BEFORE INSERT ON shop.orders FOR EACH ROW EXECUTE FUNCTION shop.f();
\unrestrict abc
"#;

#[test]
fn dump_loads() {
    let catalog = Catalog::parse_postgres(DUMP).unwrap();
    let map = Map::new(&catalog, &[]);
    assert_eq!(
        map.tables.keys().collect::<Vec<_>>(),
        ["events", "orders", "users"]
    );
    assert!(map.tables["events"].partitioned);
    assert_eq!(map.tables["users"].primary_key, ["id"]);
    assert_eq!(map.relations[0].to, "users");
    let column = |name| catalog.table("users").unwrap().column(name).unwrap();
    assert!(column("id").generated && !column("id").is_required());
    assert!(column("up").generated);
    assert_eq!(column("nick").collation(), Some("c"));
}

#[test]
fn indexes_keep_what_limits_their_use() {
    let catalog = Catalog::parse_postgres(DUMP).unwrap();
    let describe = |table: &str, name: &str| {
        let indexes = &catalog.table(table).unwrap().indexes;
        indexes.iter().find(|i| i.name == name).unwrap().describe()
    };
    assert_eq!(
        describe("orders", "live"),
        "(status) where deleted_at is null"
    );
    assert_eq!(
        describe("orders", "recent"),
        "(user_id, created_at desc nulls last) include (status)"
    );
    assert_eq!(describe("users", "low"), "(lower(email))");
    assert_eq!(
        describe("users", "trg"),
        "(email public.gin_trgm_ops) using a search method"
    );
    let recent = catalog
        .table("orders")
        .unwrap()
        .indexes
        .iter()
        .find(|i| i.name == "recent");
    let made = &recent.unwrap().parts[1];
    assert!(made.desc && !made.nulls_first);
}

#[test]
fn a_changed_condition_is_a_change() {
    let after = DUMP.replace("(deleted_at IS NULL)", "(deleted_at IS NOT NULL)");
    let before = Catalog::parse_postgres(DUMP).unwrap();
    let changes = schema_changes(&before, &Catalog::parse_postgres(&after).unwrap());
    assert_eq!(
        changes[0].changes,
        [
            "index orders.live (status) where deleted_at is null was dropped",
            "index orders.live (status) where deleted_at is not null was added",
        ]
    );
}

#[test]
fn unknown_statements_are_refused_with_their_line() {
    let error = Catalog::parse_postgres("SET a = 1;\nTRUNCATE x;").unwrap_err();
    assert!(error.starts_with("line 2"), "{error}");
}

fn codes(schema: &str, sql: &str) -> Vec<&'static str> {
    let catalog = Catalog::parse_postgres(schema).unwrap();
    let statements = weir::lower::lower_script(sql, "q.sql", &catalog).unwrap();
    let found = weir::analyze::analyze(&statements[0], &catalog);
    found.iter().map(|d| d.code).collect()
}

const T: &str = "
create table t (id int primary key, a int not null, b int, s text not null, on_sale boolean not null, tags text[]);
create table o (id int primary key, t_id int not null, k int);
create index ia on t (a);
create index low on t (lower(s));
create index sale on t (on_sale);
create index tags on t using gin (tags);
create index live on t (s) where b is null;
create index ot on o (t_id);";

#[test]
fn conditions_that_an_index_serves() {
    for sql in [
        "select id from t where a = any ($1)",
        "select id from t where a = any (array[1, 2])",
        "select id from t where lower(s) = 'a'",
        "select id from t where lower(s::text) = 'a'::text",
        "select id from t where on_sale",
        "select id from t where not on_sale",
        "select id from t where tags @> array['x']",
        "select id from t where s = 'a' and b is null",
        "update t set b = o.k from o where o.t_id = t.id and t.a = 1",
        "delete from t using o where o.t_id = t.id and o.id = 1",
    ] {
        assert!(codes(T, sql).is_empty(), "{sql}: {:?}", codes(T, sql));
    }
}

#[test]
fn conditions_that_no_index_serves() {
    for sql in [
        "select id from t where s = 'a'",
        "select id from t where s = 'a' and b = 1",
        "select id from t where a is not distinct from 1",
        "delete from t where b = 1",
    ] {
        assert_eq!(codes(T, sql), ["full-scan"], "{sql}");
    }
    assert_eq!(
        codes(T, "select id from t where s ilike 'a%'"),
        ["full-scan", "unindexable-pattern"]
    );
    assert_eq!(
        codes(T, "select id from t where s ~ '^a'"),
        ["full-scan", "unindexable-pattern"]
    );
}

#[test]
fn sorting_the_rest_in_batches_keeps_a_limit_bounded() {
    assert!(codes(T, "select id from t order by a, s limit 5").is_empty());
    assert_eq!(
        codes(T, "select id from t order by s, a limit 5"),
        ["limit-not-bounding"]
    );
    // The index has NULL last and is read forwards, or first and backwards.
    let nullable = "create table n (id int primary key, a int); create index ia on n (a);";
    assert!(codes(nullable, "select id from n order by a limit 5").is_empty());
    assert!(codes(nullable, "select id from n order by a desc limit 5").is_empty());
    assert_eq!(
        codes(
            nullable,
            "select id from n order by a desc nulls last limit 5"
        ),
        ["limit-not-bounding"]
    );
    assert!(
        codes(
            T,
            "select distinct on (a) a, s from t order by a, id limit 5"
        )
        .is_empty()
    );
}

#[test]
fn writes() {
    let schema =
        "create table w (id int generated always as identity primary key, a int not null, b int);";
    // The rest gets defaults, which PostgreSQL allows without a column list.
    assert!(codes(schema, "insert into w values (default, 1)").is_empty());
    assert_eq!(
        codes(schema, "insert into w values (default)"),
        ["missing-value"]
    );
    assert_eq!(
        codes(schema, "insert into w default values"),
        ["missing-value"]
    );
    assert_eq!(
        codes(schema, "insert into w (id, a) values (1, 1)"),
        ["generated-column"]
    );
    assert!(codes(schema, "insert into w (a) values (1) on conflict (id) do update set b = excluded.b returning id").is_empty());
    assert_eq!(
        codes(
            schema,
            "insert into w (a) values (1) on conflict (a) do nothing"
        ),
        ["missing-index"]
    );
    assert_eq!(
        codes(schema, "insert into w (a) values (1) returning nope"),
        ["not-understood"]
    );
}
