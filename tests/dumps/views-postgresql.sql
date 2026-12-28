--
-- PostgreSQL database dump
--


-- Dumped from database version 17.12 (Debian 17.12-1.pgdg13+1)
-- Dumped by pg_dump version 17.12 (Debian 17.12-1.pgdg13+1)

SET statement_timeout = 0;
SET lock_timeout = 0;
SET idle_in_transaction_session_timeout = 0;
SET transaction_timeout = 0;
SET client_encoding = 'UTF8';
SET standard_conforming_strings = on;
SELECT pg_catalog.set_config('search_path', '', false);
SET check_function_bodies = false;
SET xmloption = content;
SET client_min_messages = warning;
SET row_security = off;

SET default_tablespace = '';

SET default_table_access_method = heap;

--
-- Name: c; Type: TABLE; Schema: public; Owner: postgres
--

CREATE TABLE public.c (
    id integer NOT NULL,
    parent_id integer,
    name character varying(20)
);


ALTER TABLE public.c OWNER TO postgres;

--
-- Name: t; Type: TABLE; Schema: public; Owner: postgres
--

CREATE TABLE public.t (
    id integer NOT NULL,
    g integer NOT NULL,
    a integer,
    b integer,
    s character varying(20)
);


ALTER TABLE public.t OWNER TO postgres;

--
-- Name: mv; Type: MATERIALIZED VIEW; Schema: public; Owner: postgres
--

CREATE MATERIALIZED VIEW public.mv AS
 SELECT g,
    count(*) AS n,
    max((s)::text) AS s
   FROM public.t
  GROUP BY g
  WITH NO DATA;


ALTER MATERIALIZED VIEW public.mv OWNER TO postgres;

--
-- Name: v1; Type: VIEW; Schema: public; Owner: postgres
--

CREATE VIEW public.v1 AS
 SELECT id,
    g,
    a
   FROM public.t
  WHERE (b > 0);


ALTER VIEW public.v1 OWNER TO postgres;

--
-- Name: vb; Type: VIEW; Schema: public; Owner: postgres
--

CREATE VIEW public.vb WITH (security_barrier='true') AS
 SELECT id,
    g
   FROM public.t
  WITH LOCAL CHECK OPTION;


ALTER VIEW public.vb OWNER TO postgres;

--
-- Name: vg; Type: VIEW; Schema: public; Owner: postgres
--

CREATE VIEW public.vg AS
 SELECT g,
    count(*) AS n
   FROM public.t
  GROUP BY g;


ALTER VIEW public.vg OWNER TO postgres;

--
-- Name: vj; Type: VIEW; Schema: public; Owner: postgres
--

CREATE VIEW public.vj AS
 SELECT t.id AS x,
    t.g AS y,
    c.name AS z
   FROM (public.t
     LEFT JOIN public.c ON ((c.id = t.id)));


ALTER VIEW public.vj OWNER TO postgres;

--
-- Name: vk; Type: VIEW; Schema: public; Owner: postgres
--

CREATE VIEW public.vk AS
SELECT
    NULL::integer AS id,
    NULL::integer AS g,
    NULL::integer AS a,
    NULL::integer AS b,
    NULL::character varying(20) AS s,
    NULL::bigint AS count;


ALTER VIEW public.vk OWNER TO postgres;

--
-- Name: vr; Type: VIEW; Schema: public; Owner: postgres
--

CREATE VIEW public.vr AS
 SELECT id,
    row_number() OVER (PARTITION BY g ORDER BY a) AS n,
    g
   FROM public.t;


ALTER VIEW public.vr OWNER TO postgres;

--
-- Name: vu; Type: VIEW; Schema: public; Owner: postgres
--

CREATE VIEW public.vu AS
 SELECT t.id,
    t.g
   FROM public.t
UNION ALL
 SELECT c.id,
    c.parent_id AS g
   FROM public.c;


ALTER VIEW public.vu OWNER TO postgres;

--
-- Name: vv; Type: VIEW; Schema: public; Owner: postgres
--

CREATE VIEW public.vv AS
 SELECT id,
    g,
    a
   FROM public.v1
  WHERE (g < 100);


ALTER VIEW public.vv OWNER TO postgres;

--
-- Name: c c_pkey; Type: CONSTRAINT; Schema: public; Owner: postgres
--

ALTER TABLE ONLY public.c
    ADD CONSTRAINT c_pkey PRIMARY KEY (id);


--
-- Name: t t_pkey; Type: CONSTRAINT; Schema: public; Owner: postgres
--

ALTER TABLE ONLY public.t
    ADD CONSTRAINT t_pkey PRIMARY KEY (id);


--
-- Name: ig; Type: INDEX; Schema: public; Owner: postgres
--

CREATE INDEX ig ON public.t USING btree (g);


--
-- Name: iga; Type: INDEX; Schema: public; Owner: postgres
--

CREATE INDEX iga ON public.t USING btree (g, a);


--
-- Name: ip; Type: INDEX; Schema: public; Owner: postgres
--

CREATE INDEX ip ON public.c USING btree (parent_id);


--
-- Name: mvg; Type: INDEX; Schema: public; Owner: postgres
--

CREATE UNIQUE INDEX mvg ON public.mv USING btree (g);


--
-- Name: vk _RETURN; Type: RULE; Schema: public; Owner: postgres
--

CREATE OR REPLACE VIEW public.vk AS
 SELECT t.id,
    t.g,
    t.a,
    t.b,
    t.s,
    count(c.id) AS count
   FROM (public.t
     LEFT JOIN public.c ON ((c.parent_id = t.id)))
  GROUP BY t.id;


--
-- PostgreSQL database dump complete
--


