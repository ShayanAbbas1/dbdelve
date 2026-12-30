-- Schema "shop_demo" exported by DBDelve: 1 table, structure and rows.
-- Each table was read on its own, not from one snapshot.
-- Only tables are written: views, routines, triggers and every other object are left out.

CREATE TABLE `shop_archive`.`orders` (
  `order_id` int NOT NULL,
  `placed_on` date NOT NULL,
  `customer` text NOT NULL,
  `item` text NOT NULL,
  `quantity` int NOT NULL,
  `total_usd` decimal(8,2) NOT NULL,
  `status` varchar(24) NOT NULL,
  PRIMARY KEY (`order_id`),
  KEY `orders_status_idx` (`status`),
  CONSTRAINT `orders_chk_1` CHECK ((`quantity` > 0))
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci COMMENT='Snapshot of shop purchases for fulfillment.';

INSERT INTO `shop_archive`.`orders` (`order_id`, `placed_on`, `customer`, `item`, `quantity`, `total_usd`, `status`) VALUES (1001, '2026-02-02', 'Maya Chen', 'Stoneware mug', 2, 48.00, 'Delivered'),
(1002, '2026-02-03', 'Theo Park', 'Pour-over kit', 1, 64.00, 'Delivered'),
(1003, '2026-02-04', 'Nina Cole', 'Glass tea jar', 3, 58.50, 'Shipped'),
(1004, '2026-02-05', 'Iris Young', 'Hiking flask', 1, 35.00, 'Shipped'),
(1005, '2026-02-06', 'Luca Diaz', 'Canvas tote', 2, 37.00, 'Packed'),
(1006, '2026-02-07', 'Maya Chen', 'Glass tea jar', 1, 19.50, 'Pending');
