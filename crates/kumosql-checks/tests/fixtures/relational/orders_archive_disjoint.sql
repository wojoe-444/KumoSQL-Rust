-- KumoSQL relational check: disjoint_keys
-- meaning: no key of `shop.sales.orders` (region, order_id) occurs in `shop.archive.orders` (region_code, id) under SQL matching
-- Zero rows: the check holds on this data. Each row is one violating key.
-- Generated text only. KumoSQL does not run it.
SELECT
  _l._k0 AS `region`,
  _l._k1 AS `order_id`,
  _l._n AS `left_rows`,
  _r._n AS `right_rows`
FROM (
  SELECT
    _t.`region` AS _k0,
    _t.`order_id` AS _k1,
    COUNT(*) AS _n
  FROM `shop.sales.orders` AS _t
  WHERE _t.`region` IS NOT NULL
    AND _t.`order_id` IS NOT NULL
  GROUP BY _t.`region`, _t.`order_id`
) AS _l
JOIN (
  SELECT
    _t.`region_code` AS _k0,
    _t.`id` AS _k1,
    COUNT(*) AS _n
  FROM `shop.archive.orders` AS _t
  WHERE _t.`region_code` IS NOT NULL
    AND _t.`id` IS NOT NULL
  GROUP BY _t.`region_code`, _t.`id`
) AS _r
  ON _l._k0 = _r._k0
    AND _l._k1 = _r._k1;
