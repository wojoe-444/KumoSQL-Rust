-- KumoSQL relational check: join_match
-- meaning: each in-scope row of `shop.sales.orders` (customer_id) matches exactly 1 in-scope row(s) of `shop.sales.customers` (customer_id, filtered) under SQL matching
-- Zero rows: the check holds on this data. Each row is one violating key.
-- Generated text only. KumoSQL does not run it.
SELECT
  _v._o0 AS `customer_id`,
  COUNT(*) AS `violating_rows`,
  _v._m AS `matches`,
  _v._r AS `violation`
FROM (
  SELECT
    _c.`customer_id` AS _o0,
    COALESCE(_p._n, 0) AS _m,
    CASE
      WHEN _c.`customer_id` IS NULL THEN 'null_key'
      WHEN _p._n IS NULL THEN 'no_match'
      WHEN _p._n > 1 THEN 'fanout'
      ELSE NULL
    END AS _r
  FROM `shop.sales.orders` AS _c
  LEFT JOIN (
    SELECT
      _t.`customer_id` AS _k0,
      COUNT(*) AS _n
    FROM `shop.sales.customers` AS _t
    WHERE (_t.`is_current` = TRUE)
      AND _t.`customer_id` IS NOT NULL
    GROUP BY _t.`customer_id`
  ) AS _p
    ON _p._k0 = _c.`customer_id`
) AS _v
WHERE _v._r IS NOT NULL
GROUP BY _v._o0, _v._m, _v._r;
