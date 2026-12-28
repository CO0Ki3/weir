CREATE TABLE `users` (`id` int AUTO_INCREMENT NOT NULL, `email` varchar(100) NOT NULL, CONSTRAINT `users_id` PRIMARY KEY(`id`), CONSTRAINT `users_email_unique` UNIQUE(`email`));
--> statement-breakpoint
CREATE TABLE `orders` (`id` int AUTO_INCREMENT NOT NULL, `user_id` int NOT NULL, `status` varchar(20) NOT NULL, `created_at` datetime NOT NULL, CONSTRAINT `orders_id` PRIMARY KEY(`id`));
--> statement-breakpoint
CREATE INDEX `idx_user_created` ON `orders` (`user_id`,`created_at`);
--> statement-breakpoint
ALTER TABLE `orders` ADD CONSTRAINT `orders_user_id_users_id_fk` FOREIGN KEY (`user_id`) REFERENCES `users`(`id`);
