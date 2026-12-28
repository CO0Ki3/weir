CREATE TABLE `posting` (
  `posting_id` bigint NOT NULL AUTO_INCREMENT,
  `company_id` bigint NOT NULL,
  `space_id` bigint NOT NULL,
  `active` tinyint(1) NOT NULL DEFAULT '1',
  PRIMARY KEY (`posting_id`),
  KEY `idx_posting_company` (`company_id`,`space_id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci;

CREATE TABLE `application` (
  `application_id` bigint NOT NULL AUTO_INCREMENT,
  `posting_id` bigint NOT NULL,
  `submitted_at` datetime DEFAULT NULL,
  `created_at` datetime NOT NULL,
  `deleted` tinyint(1) NOT NULL DEFAULT '0',
  PRIMARY KEY (`application_id`),
  KEY `idx_application_posting` (`posting_id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci;

CREATE TABLE `review` (
  `review_id` bigint NOT NULL AUTO_INCREMENT,
  `application_id` bigint NOT NULL,
  `round_id` bigint NOT NULL,
  `deleted` tinyint(1) NOT NULL DEFAULT '0',
  PRIMARY KEY (`review_id`),
  KEY `idx_review_application` (`application_id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci;

CREATE TABLE `review_sector` (
  `review_sector_id` bigint NOT NULL AUTO_INCREMENT,
  `review_id` bigint NOT NULL,
  PRIMARY KEY (`review_sector_id`),
  KEY `idx_review_sector_review` (`review_id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci;

CREATE TABLE `mail` (
  `mail_id` bigint NOT NULL AUTO_INCREMENT,
  `application_id` bigint NOT NULL,
  `notice_id` bigint DEFAULT NULL,
  `status` varchar(20) NOT NULL,
  PRIMARY KEY (`mail_id`),
  KEY `idx_mail_application` (`application_id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci;
