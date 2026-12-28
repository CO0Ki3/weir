CREATE TABLE "users" ("id" serial PRIMARY KEY NOT NULL, "email" varchar(100) NOT NULL, CONSTRAINT "users_email_unique" UNIQUE("email"));
--> statement-breakpoint
CREATE TABLE "orders" ("id" serial PRIMARY KEY NOT NULL, "user_id" integer NOT NULL REFERENCES "users"("id"), "status" varchar(20) NOT NULL, "created_at" timestamp with time zone NOT NULL);
--> statement-breakpoint
CREATE INDEX "idx_user_created" ON "orders" USING btree ("user_id","created_at");
