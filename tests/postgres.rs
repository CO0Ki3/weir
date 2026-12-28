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
        "(user_id, created_at desc nulls last)"
    );
    assert_eq!(describe("users", "low"), "(lower(email))");
    assert_eq!(
        describe("users", "trg"),
        "(email public.gin_trgm_ops) using a search method"
    );
    // NULLS LAST is not the order that `ORDER BY created_at DESC` asks for.
    let recent = catalog
        .table("orders")
        .unwrap()
        .indexes
        .iter()
        .find(|i| i.name == "recent");
    assert_eq!(recent.unwrap().parts.len(), 1);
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
