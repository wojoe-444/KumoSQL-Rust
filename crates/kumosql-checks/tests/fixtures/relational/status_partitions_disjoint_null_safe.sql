-- KumoSQL relational check: disjoint_keys
-- meaning: no key of `shop.sales.subscriptions` (account_id, filtered) occurs in `shop.sales.subscriptions` (account_id, filtered) under null-safe matching
-- Zero rows: the check holds on this data. Each row is one violating key.
-- Generated text only. KumoSQL does not run it.
SELECT
  _l._k0 AS `account_id`,
  _l._n AS `left_rows`,
  _r._n AS `right_rows`
FROM (
  SELECT
    _t.`account_id` AS _k0,
    COUNT(*) AS _n
  FROM `shop.sales.subscriptions` AS _t
  WHERE (_t.`status` = 'active')
  GROUP BY _t.`account_id`
) AS _l
JOIN (
  SELECT
    _t.`account_id` AS _k0,
    COUNT(*) AS _n
  FROM `shop.sales.subscriptions` AS _t
  WHERE (_t.`status` = 'cancelled')
  GROUP BY _t.`account_id`
) AS _r
  ON _l._k0 IS NOT DISTINCT FROM _r._k0;
