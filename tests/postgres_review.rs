//! Cases that a review found, each confirmed on PostgreSQL 17.

use weir::analyze::analyze;
use weir::catalog::Catalog;
use weir::diff::compare;
use weir::lower::lower_script;

fn codes(schema: &str, sql: &str) -> Vec<&'static str> {
    let catalog = Catalog::parse_postgres(schema).unwrap();
    let statements = lower_script(sql, "q.sql", &catalog).unwrap();
    analyze(&statements[0], &catalog)
        .iter()
        .map(|d| d.code)
        .collect()
}

fn worse(before: &str, after: &str, sql: &str) -> Vec<&'static str> {
    let (before, after) = (
        Catalog::parse_postgres(before).unwrap(),
        Catalog::parse_postgres(after).unwrap(),
    );
    let old = lower_script(sql, "q.sql", &before).unwrap();
    let new = lower_script(sql, "q.sql", &after).unwrap();
    let change = compare((&old[0], &before), (&new[0], &after), &Default::default());
    change.worse.iter().map(|d| d.code).collect()
}

const USERS: &str = "create table users (id int primary key, tenant int not null, tags text[], meta jsonb, active boolean not null, x int, s text);
create table posts (id int primary key, author_id int not null, score int);
create index pa on posts (author_id);";

#[test]
fn functions_that_return_sets_repeat_rows() {
    for sql in [
        "select distinct id, unnest(tags) from users",
        "select distinct id from (select id, unnest(tags) tag from users) s",
        "select id, jsonb_array_elements(meta), count(*) from users group by id, jsonb_array_elements(meta)",
    ] {
        assert!(!codes(USERS, sql).contains(&"redundant-aggregate"), "{sql}");
    }
    let own = format!(
        "{USERS} create function many(int) returns setof int language sql as $$ select 1 $$;"
    );
    assert!(codes(&own, "select distinct id, many(id) from users").is_empty());
    assert_eq!(
        codes(USERS, "select distinct id, upper(s) from users"),
        ["redundant-aggregate"]
    );
}

#[test]
fn keys_do_not_cover_child_tables() {
    let schema = "create table par (id int primary key, a text not null); create table chi (b int) inherits (par);";
    assert!(codes(schema, "select id from par group by id").is_empty());
    assert_eq!(
        codes(schema, "select b from chi where id = 1"),
        ["full-scan"]
    );
}

#[test]
fn conditions_that_keep_unmatched_rows() {
    let join =
        "select u.id from users u left join posts p on p.author_id = u.id where u.id = 1 and";
    for condition in [
        "p.id <> all($1)",
        "not ((p.score > 1) is true)",
        "(p.score > 1) is not true",
    ] {
        assert!(
            codes(USERS, &format!("{join} {condition}")).is_empty(),
            "{condition}"
        );
    }
    let full = "select u.id from users u full join posts p on p.author_id = u.id where p.id = 1";
    assert!(!codes(USERS, full).contains(&"outer-join-nullified"));
}

#[test]
fn on_conflict_targets() {
    let t = "create table u (id int primary key, email text not null, del int);";
    let plain = format!("{t} create unique index ue on u (email);");
    let partial = format!("{t} create unique index ue on u (email) where del is null;");
    let sql = "insert into u (id, email) values ($1, $2) on conflict (email) do nothing";
    assert_eq!(worse(&plain, &partial, sql), ["missing-index"]);
    let sql = "insert into u (id, email) values ($1, $2) on conflict (email) where del is null do nothing";
    assert!(worse(&plain, &partial, sql).is_empty());
    let named = |n: &str| format!("{t} alter table only u add constraint {n} unique (email);");
    let sql = "insert into u (id, email) values ($1, $2) on conflict on constraint uq do nothing";
    assert_eq!(worse(&named("uq"), &named("uq2"), sql), ["missing-index"]);
    let sql = "insert into u (id, email) values ($1, $2) on conflict (lower(email)) do nothing";
    assert!(codes(&plain, sql).is_empty());
}

#[test]
fn changed_types() {
    let schema = |a_id: &str, c: &str| {
        format!(
            "create table a (id int primary key); create table b (id int primary key, a_id {a_id}, c {c}); create index ba on b (a_id);"
        )
    };
    let before = schema("int", "boolean");
    let join = "select a.id from b join a on a.id = b.a_id where b.id = 5";
    assert_eq!(
        worse(&before, &schema("numeric", "boolean"), join),
        ["full-scan"]
    );
    assert!(worse(&before, &schema("uuid", "boolean"), join).contains(&"type-mismatch"));
    assert!(
        worse(
            &before,
            &schema("uuid", "boolean"),
            "select id from b where a_id = 5"
        )
        .contains(&"type-mismatch")
    );
    assert_eq!(
        worse(
            &before,
            &schema("int", "int"),
            "select id from b where id = 1 and c = true"
        ),
        ["type-mismatch"]
    );
    assert!(worse(&before, &schema("bigint", "boolean"), join).is_empty());
    assert!(
        codes(
            &before,
            "select id from b where id = 1 and c = 'true' and a_id = '5'"
        )
        .is_empty()
    );
}

#[test]
fn other_index_methods_are_no_replacement() {
    let t = "create table t (id int primary key, c text not null, p point);";
    let btree = format!("{t} create index i on t (c);");
    let brin = format!("{t} create index i on t using brin (c);");
    assert_eq!(
        worse(&btree, &brin, "select id from t where c = 'abc'"),
        ["index-lost"]
    );
    assert!(codes(&brin, "select id from t where c = 'abc'").is_empty());
    let trigram = format!("{t} create index g on t using gin (c gin_trgm_ops);");
    let sql = "select id from t where c >= 'fff0' and c < 'fff1'";
    assert_eq!(
        worse(
            &format!("{btree} create index g on t using gin (c gin_trgm_ops);"),
            &trigram,
            sql
        ),
        ["full-scan"]
    );
    assert!(!codes(&trigram, "select id from t where c ilike '%x%'").contains(&"full-scan"));
    let near = "select id from t order by p <-> $1 limit 5";
    let gist = format!("{t} create index n on t using gist (p);");
    assert!(codes(&gist, near).is_empty());
    assert_eq!(worse(&gist, t, near), ["limit-not-bounding"]);
}

#[test]
fn partial_indexes_whose_condition_follows() {
    let index =
        |condition: &str| format!("{USERS} create index i on users (tenant) where {condition};");
    for (condition, query) in [
        ("active", "tenant = 1 and active = true"),
        ("active", "tenant = 1 and active"),
        ("(NOT active)", "tenant = 1 and active = false"),
        ("(x IS NOT NULL)", "tenant = 1 and x in (1, 2)"),
        ("(x IS NOT NULL)", "tenant = 1 and x = any($1)"),
        (
            "(s = ANY (ARRAY['a'::text, 'b'::text]))",
            "tenant = 1 and s in ('a', 'b')",
        ),
        (
            "(s = ANY (ARRAY['a'::text, 'b'::text]))",
            "tenant = 1 and s = 'a'",
        ),
        ("(x > 0)", "tenant = 1 and x = 5"),
        ("(x > 0)", "tenant = 1 and x > 3"),
    ] {
        let sql = format!("select id from users where {query}");
        assert!(
            codes(&index(condition), &sql).is_empty(),
            "{condition} / {query}"
        );
    }
    for (condition, query) in [
        ("active", "tenant = 1 and active = false"),
        ("(x > 0)", "tenant = 1 and x = 0"),
        ("(x > 0)", "tenant = 1 and x > -1"),
        ("(x > 0)", "tenant = 1 and x = $1"),
        ("(s = 'a'::text)", "tenant = 1 and s in ('a', 'b')"),
        ("(x IS NOT NULL)", "tenant = 1 and (x = 1 or s = 'a')"),
    ] {
        let sql = format!("select id from users where {query}");
        assert!(
            codes(&index(condition), &sql).contains(&"full-scan"),
            "{condition} / {query}"
        );
    }
}

#[test]
fn aggregates_that_are_easy_to_miss() {
    let own = format!(
        "{USERS} create aggregate public.median(int) (sfunc = array_append, stype = int[]);"
    );
    for sql in [
        "select tenant, median(id) from users group by tenant",
        "select tenant, covar_pop(id, x) from users group by tenant",
        "select tenant, rank(3) within group (order by x) from users group by tenant",
        "select tenant, count(*) filter (where active) from users group by tenant",
    ] {
        assert!(codes(&own, sql).is_empty(), "{sql}: {:?}", codes(&own, sql));
    }
    assert!(
        codes(
            USERS,
            "select tenant, count(*) from users group by rollup (tenant)"
        )
        .is_empty()
    );
}

#[test]
fn inserts_that_postgres_accepts() {
    let schema = "create domain d as int default 1;
        create function f() returns trigger language plpgsql as $$ begin return new; end $$;
        create table art (id int primary key, slug text not null);
        create trigger t before insert on art for each row execute function f();
        create table dom (id int primary key, n d not null);
        create table idt (id int generated always as identity primary key, v int);";
    assert!(codes(schema, "insert into art (id) values (1)").is_empty());
    assert!(codes(schema, "insert into dom (id) values (1)").is_empty());
    assert!(
        codes(
            schema,
            "insert into idt (id, v) overriding system value values (1, 2)"
        )
        .is_empty()
    );
}

#[test]
fn statements_that_drivers_send() {
    for sql in [
        "select exists (select 1 from users where id = $1)",
        "select 1",
        "select id from users where (tenant, id) > ($1, $2) and id = 1",
        "select id from users where (id, tenant) in (($1, $2), ($3, $4))",
        "select id from users where id = 1 and active is not true",
        "select id from users where id = 1 for no key update",
        "select id from users where id = 1 for key share of users",
        "insert into posts (id, author_id) values (1, 2) returning (xmax = 0) as inserted",
        "select ctid, u.xmin from users u where id = 1",
        "select row_to_json(u), to_jsonb(u.*) from users u where u.id = 1",
        "select u.id from unnest($1::int[]) as k (id) join users u on u.id = k.id",
        "select u.id from generate_series(1, 5) n join users u on u.id = n",
        "select u.id from (values (1), (2)) v (i) join users u on u.id = v.i",
        "with gone as (delete from posts where id = 1 returning author_id) select u.id from users u join gone g on g.author_id = u.id",
        "with made as (insert into posts (id, author_id) values (1, 2) returning id) select id from made",
    ] {
        let found = codes(USERS, sql);
        assert!(
            found.iter().all(|c| *c == "not-modelled"),
            "{sql}: {found:?}"
        );
    }
    assert_eq!(
        codes(USERS, "select exists (select 1 from users where s = $1)"),
        ["full-scan"]
    );
    // How Django inserts many rows.
    let bulk = "insert into posts (id, author_id) select * from unnest(($1)::int[], ($2)::int[]) returning id";
    assert!(codes(USERS, bulk).is_empty());
    let short = "insert into posts (id, author_id) select * from unnest($1::int[])";
    assert_eq!(codes(USERS, short), ["missing-value"]);
}

#[test]
fn dumps_with_unusual_statements() {
    let dump = r#"
CREATE USER MAPPING FOR postgres SERVER s;
CREATE FUNCTION f(a integer) RETURNS integer
    LANGUAGE sql
    BEGIN ATOMIC
 SELECT CASE WHEN a > 1 THEN 1 ELSE 2 END;
 SELECT 3;
END;
CREATE TABLE public.t (
    id integer NOT NULL,
    identity text,
    p integer
)
PARTITION BY RANGE (id);
CREATE TABLE public.o (id integer NOT NULL, t_id integer);
CREATE RULE r AS ON DELETE TO public.o DO INSTEAD ( UPDATE public.o SET t_id = 1; UPDATE public.o SET t_id = 2; );
CREATE VIEW public.v AS SELECT id FROM public.t;
ALTER TABLE ONLY public.v ALTER COLUMN id SET DEFAULT 5;
ALTER TABLE ONLY public.t ALTER COLUMN p SET STATISTICS 100;
ALTER TABLE ONLY public.t ALTER COLUMN identity SET STORAGE EXTERNAL;
ALTER TABLE ONLY public.t ALTER COLUMN p SET (n_distinct=5);
ALTER TABLE ONLY public.t ALTER COLUMN identity SET DEFAULT 'x'::text;
ALTER TABLE ONLY public.t ADD CONSTRAINT t_pkey PRIMARY KEY (id);
CREATE INDEX ip ON ONLY public.t USING btree (p);
CREATE INDEX ig ON public.t USING gist (identity public.gist_trgm_ops (siglen='32'));
ALTER TABLE ONLY public.o ADD CONSTRAINT fk FOREIGN KEY (t_id) REFERENCES public.t(id) ON DELETE SET NULL (t_id);
"#;
    let catalog = Catalog::parse_postgres(dump).unwrap();
    let table = catalog.table("t").unwrap();
    assert_eq!(table.indexes.len(), 3);
    assert!(table.column("identity").unwrap().has_default);
    assert_eq!(catalog.table("o").unwrap().foreign_keys.len(), 1);
}
