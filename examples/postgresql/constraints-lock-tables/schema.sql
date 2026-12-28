CREATE TABLE public.users (
    id bigint NOT NULL,
    email character varying(100)
);
ALTER TABLE ONLY public.users ADD CONSTRAINT users_pkey PRIMARY KEY (id);
CREATE TABLE public.orders (
    id bigint NOT NULL,
    user_id bigint,
    total integer
);
