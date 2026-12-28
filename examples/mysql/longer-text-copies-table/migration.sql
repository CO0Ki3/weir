-- Up to 63 characters fit into 255 bytes, and only a longer one needs a copy.
ALTER TABLE `products` MODIFY `name` varchar(60) NOT NULL;
ALTER TABLE `products` MODIFY `name` varchar(100) NOT NULL;
ALTER TABLE `products` MODIFY `summary` varchar(500);
