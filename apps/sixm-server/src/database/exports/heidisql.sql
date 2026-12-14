-- --------------------------------------------------------
-- Host:                         127.0.0.1
-- Server version:               10.4.32-MariaDB - mariadb.org binary distribution
-- --------------------------------------------------------

/*!40101 SET NAMES utf8 */;
/*!50503 SET NAMES utf8mb4 */;

-- Dumping database structure for game
CREATE DATABASE IF NOT EXISTS `game` /*!40100 DEFAULT CHARACTER SET utf8mb4 COLLATE utf8mb4_general_ci */;
USE `game`;

-- Dumping structure for table game.jobs
CREATE TABLE IF NOT EXISTS `jobs` (
  `name` varchar(50) NOT NULL,
  `label` varchar(50) DEFAULT NULL,
  `whitelisted` tinyint(1) NOT NULL DEFAULT 0,
  PRIMARY KEY (`name`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_general_ci;

-- Dumping data for table game.jobs: ~2 rows (approximately)
INSERT INTO `jobs` (`name`, `label`, `whitelisted`) VALUES
	('police', 'LSPD', 1),
	('taxi', 'Taxi', 0);

-- Dumping structure for table game.job_grades
CREATE TABLE IF NOT EXISTS `job_grades` (
  `id` int(11) NOT NULL AUTO_INCREMENT,
  `job_name` varchar(50) DEFAULT NULL,
  `grade` int(11) NOT NULL,
  `salary` int(11) NOT NULL,
  `skin` longtext NOT NULL,
  PRIMARY KEY (`id`),
  KEY `FK_job_grades_jobs` (`job_name`),
  CONSTRAINT `FK_job_grades_jobs` FOREIGN KEY (`job_name`) REFERENCES `jobs` (`name`) ON DELETE CASCADE ON UPDATE CASCADE
) ENGINE=InnoDB AUTO_INCREMENT=3 DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_general_ci;

INSERT INTO `job_grades` (`id`, `job_name`, `grade`, `salary`, `skin`) VALUES
	(1, 'police', 0, 200, '{}'),
	(2, 'taxi', 0, 100, '{"tshirt_1":58}');

/*!40103 SET TIME_ZONE=IFNULL(@OLD_TIME_ZONE, 'system') */;
