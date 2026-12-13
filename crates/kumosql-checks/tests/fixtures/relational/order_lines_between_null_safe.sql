-- KumoSQL relational check: join_match
-- meaning: each in-scope row of `shop.sales.orders` (region, order_id) matches between 1 and 50 in-scope row(s) of `shop.sales.order_lines` (region, order_id) under null-safe matching
-- Zero rows: the check holds on this data. Each row is one violating key.
-- Generated text only. KumoSQL does not run it.
SELECT
  _v._o0 AS `region`,
  _v._o1 AS `order_id`,
  COUNT(*) AS `violating_rows`,
  _v._m AS `matches`,
  _v._r AS `violation`
FROM (
  SELECT
    _c.`region` AS _o0,
    _c.`order_id` AS _o1,
    COALESCE(_p._n, 0) AS _m,
    CASE
      WHEN _p._n IS NULL THEN 'no_match'
      WHEN _p._n > 50 THEN 'fanout'
      ELSE NULL
    END AS _r
  FROM `shop.sales.orders` AS _c
  LEFT JOIN (
    SELECT
      _t.`region` AS _k0,
      _t.`order_id` AS _k1,
      COUNT(*) AS _n
    FROM `shop.sales.order_lines` AS _t
    GROUP BY _t.`region`, _t.`order_id`
  ) AS _p
    ON _p._k0 IS NOT DISTINCT FROM _c.`region`
      AND _p._k1 IS NOT DISTINCT FROM _c.`order_id`
) AS _v
WHERE _v._r IS NOT NULL
GROUP BY _v._o0, _v._o1, _v._m, _v._r;
