-- ----------------------------------------------------------------
-- Daily orders rollup
-- ----------------------------------------------------------------
--------------------------------------------------------------------

CREATE OR REPLACE TABLE analytics.orders_daily AS
SELECT DATE(created_at) AS day, COUNT(*) AS orders -- ---
FROM raw.orders
GROUP BY day;

-- ---------------------------
-- Totals
-- ---------------------------
CREATE OR REPLACE VIEW analytics.order_totals AS
SELECT '---' AS marker, SUM(orders) AS total
FROM analytics.orders_daily;
