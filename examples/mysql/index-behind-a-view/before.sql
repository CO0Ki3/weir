CREATE TABLE `orders` (
  `id` int NOT NULL,
  `user_id` int NOT NULL,
  `status` varchar(20) NOT NULL,
  PRIMARY KEY (`id`),
  KEY `idx_user` (`user_id`)
);
/*!50001 CREATE ALGORITHM=UNDEFINED */
/*!50001 VIEW `paid_orders` AS select `orders`.`id` AS `id`,`orders`.`user_id` AS `user_id` from `orders` where (`orders`.`status` = 'PAID') */;
