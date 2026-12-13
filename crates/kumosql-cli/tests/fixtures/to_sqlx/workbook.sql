CREATE OR REPLACE TABLE analytics.orders_clean AS
SELECT id AS order_id, CAST(amount AS NUMERIC) AS amount
FROM raw.orders
WHERE status != 'test';

CREATE OR REPLACE VIEW analytics.order_totals AS
SELECT order_id, SUM(amount) AS total
FROM analytics.orders_clean
GROUP BY order_id;
