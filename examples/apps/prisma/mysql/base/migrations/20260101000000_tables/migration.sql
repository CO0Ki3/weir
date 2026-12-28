CREATE TABLE `users` (`id` INTEGER NOT NULL AUTO_INCREMENT, `email` VARCHAR(100) NOT NULL, UNIQUE INDEX `users_email_unique`(`email`), PRIMARY KEY (`id`));
CREATE TABLE `orders` (`id` INTEGER NOT NULL AUTO_INCREMENT, `user_id` INTEGER NOT NULL, `status` VARCHAR(20) NOT NULL, `created_at` DATETIME(3) NOT NULL, INDEX `idx_user_created`(`user_id`, `created_at`), PRIMARY KEY (`id`));
ALTER TABLE `orders` ADD CONSTRAINT `orders_user_id_fkey` FOREIGN KEY (`user_id`) REFERENCES `users`(`id`) ON DELETE RESTRICT ON UPDATE CASCADE;
