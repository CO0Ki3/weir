CREATE INDEX `idx_user` ON `orders` (`user_id`);
--> statement-breakpoint
DROP INDEX `idx_user_created` ON `orders`;
