-- Select all and run together. Each table is copied separately, without a shared snapshot.
-- Copies only visible base tables and columns. Excludes foreign keys, views, routines, triggers and grants.
-- A zero AUTO_INCREMENT value requires NO_AUTO_VALUE_ON_ZERO. Otherwise error 1242 stops that insert.
-- DDL commits immediately. If a statement fails, do not choose Continue. Later statements can write into an existing database of this name.
CREATE DATABASE `shop_demo_copy`;

CREATE TABLE `shop_demo_copy`.`customers` LIKE `shop_demo`.`customers`;
INSERT INTO `shop_demo_copy`.`customers` (`customer_id`, `customer_name`, `city`, `joined_on`) SELECT `customer_id`, `customer_name`, `city`, `joined_on` FROM `shop_demo`.`customers`;

CREATE TABLE `shop_demo_copy`.`orders` LIKE `shop_demo`.`orders`;
INSERT INTO `shop_demo_copy`.`orders` (`order_id`, `placed_on`, `customer`, `item`, `quantity`, `total_usd`, `status`) SELECT `order_id`, `placed_on`, `customer`, `item`, `quantity`, `total_usd`, `status` FROM `shop_demo`.`orders`;

CREATE TABLE `shop_demo_copy`.`products` LIKE `shop_demo`.`products`;
INSERT INTO `shop_demo_copy`.`products` (`sku`, `product_name`, `unit_price`, `in_stock`) SELECT `sku`, `product_name`, `unit_price`, `in_stock` FROM `shop_demo`.`products`;
