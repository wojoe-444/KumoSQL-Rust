CREATE TABLE `shop.raw.orders` (
  order_id INT64, customer_id INT64, amount NUMERIC, discount NUMERIC, status STRING, region STRING
);
CREATE TABLE `shop.raw.items` (order_id INT64, sku STRING, quantity INT64);
