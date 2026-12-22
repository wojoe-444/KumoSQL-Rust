//! Staging mirrors and their sources share one core.

use super::*;

/// Routes and stops as declared sources, a mirror of each, and four reports on the two.
fn project(mirror_where: &str, column: &str) -> Pipeline {
    let mut files = BTreeMap::from([(
        "workflow_settings.yaml".to_string(),
        "defaultProject: p\ndefaultDataset: d\n".to_string(),
    )]);
    for table in ["routes", "stops"] {
        files.insert(
            format!("definitions/sources/{table}.sqlx"),
            format!("config {{ type: \"declaration\", schema: \"raw\", name: \"{table}\" }}\n"),
        );
        let raw = format!("${{ref(\"raw\", \"{table}\")}}");
        files.insert(
            format!("definitions/stg/{table}.sqlx"),
            format!(
                "config {{ type: \"incremental\", schema: \"stg\", name: \"{table}\" }}\n\
                 WITH base AS (SELECT * EXCEPT (loaded_at) FROM {raw}),\n\
                 ts AS (SELECT id, loaded_at FROM {raw}),\n\
                 re_base AS (SELECT base.*, ts.loaded_at, FARM_FINGERPRINT(TO_JSON_STRING(base)) AS content_hash FROM base INNER JOIN ts ON base.id = ts.id)\n\
                 SELECT re_base.*, UPPER(re_base.region) AS region_code,\n\
                 CASE WHEN prev.id IS NOT NULL AND prev.content_hash = re_base.content_hash THEN prev.last_modified_ts ELSE CURRENT_DATETIME('UTC') END AS last_modified_ts\n\
                 FROM re_base LEFT JOIN ${{self()}} AS prev ON re_base.id = prev.id {mirror_where}\n"
            ),
        );
    }
    for (name, dataset, extra) in [
        ("a", "raw", "s.stop_name"),
        ("b", "raw", "s.zone"),
        ("c", "stg", "s.stop_name"),
        ("e", "stg", column),
    ] {
        files.insert(
            format!("definitions/rpt/{name}.sqlx"),
            format!(
                "config {{ type: \"table\", schema: \"rpt\", name: \"{name}\" }}\n\
                 SELECT r.id, r.name, {extra} FROM ${{ref(\"{dataset}\", \"routes\")}} AS r \
                 JOIN ${{ref(\"{dataset}\", \"stops\")}} AS s ON s.route_id = r.id\n"
            ),
        );
    }
    kumosql_pipeline::loader::load_from_files(&files, None).unwrap()
}

fn cluster_of(pipeline: &Pipeline) -> SharedCoreCluster {
    let mut report = find_shared_cores(pipeline, &SharedCoreOptions::default());
    assert_eq!(report.clusters.len(), 1, "{:?}", report.clusters);
    report.clusters.remove(0)
}

fn assert_one_join_over_the_sources(c: &SharedCoreCluster) {
    assert_eq!(
        c.models,
        ["p.rpt.a", "p.rpt.b", "p.rpt.c", "p.rpt.e"],
        "{c:?}"
    );
    let joins: Vec<&[String; 2]> = c.joins.iter().map(|j| &j.tables).collect();
    assert_eq!(
        joins,
        [&["p.raw.routes".to_string(), "p.raw.stops".to_string()]]
    );
}

#[test]
fn readers_of_a_mirror_and_of_its_source_share_one_core_read_from_the_mirror() {
    let c = cluster_of(&project("", "s.region_code"));
    assert_one_join_over_the_sources(&c);
    let sql = c.base.sql.as_deref().unwrap();
    assert!(
        sql.contains("p.stg.routes") && sql.contains("p.stg.stops"),
        "{sql}"
    );
    for consumer in &c.consumers {
        assert!(consumer.rewrite_sql.is_some(), "{consumer:?}");
        assert_eq!(consumer.status, "hypothesis");
    }
    let raw = c.consumers.iter().find(|c| c.model == "p.rpt.a").unwrap();
    assert!(
        raw.notes
            .iter()
            .any(|n| n == "takes p.raw.routes and p.stg.routes to hold the same rows"),
        "{raw:?}"
    );
}

#[test]
fn a_filtered_mirror_clusters_but_does_not_stand_in_for_its_source() {
    let c = cluster_of(&project("WHERE re_base.name IS NOT NULL", "s.zone"));
    assert_one_join_over_the_sources(&c);
    // whichever side the base reads, the readers of the other get no rewrite
    let base_reads_mirror = c.base.sql.as_deref().is_some_and(|s| s.contains("p.stg."));
    for consumer in &c.consumers {
        let reads_mirror = ["p.rpt.c", "p.rpt.e"].contains(&consumer.model.as_str());
        assert_eq!(
            consumer.rewrite_sql.is_some(),
            reads_mirror == base_reads_mirror,
            "{consumer:?}"
        );
    }
}

#[test]
fn only_columns_the_mirror_copies_cross_to_the_source() {
    let report = find_shared_cores(&project("", "s.region_code"), &SharedCoreOptions::default());
    let c = &report.clusters[0];
    // `region_code` is the mirror's own column, so the core reads the mirror
    let own = c.consumers.iter().find(|c| c.model == "p.rpt.e").unwrap();
    assert!(own.rewrite_sql.is_some(), "{own:?}");
}
