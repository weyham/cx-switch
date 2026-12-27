//! config.rs 测试：入口校验、JSON 解析、示例配置与聚合模型 ID。

use halcyon_core::config::*;

fn cfg_with_entries(entries: &[(&str, &str)]) -> ResolvedConfig {
    let mut map = std::collections::BTreeMap::new();
    for (name, upstream) in entries {
        map.insert(
            name.to_string(),
            UpstreamEntry {
                upstream: upstream.to_string(),
                models: vec![EntryModel {
                    id: "m".to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
    }
    ResolvedConfig::try_from(Config {
        entries: map,
        ..Default::default()
    })
    .unwrap()
}

#[test]
fn resolve_aggregated_requires_exact_entry_and_model() {
    let c = cfg_with_entries(&[
        ("ds", "https://api.deepseek.com"),
        ("kimi", "https://api.kimi.com/coding/v1"),
    ]);
    assert_eq!(c.resolve_aggregated("kimi", "m").unwrap().name, "kimi");
    assert!(matches!(
        c.resolve_aggregated("other", "m"),
        Err(AggregatedError::UnknownEntry(_))
    ));
    assert!(matches!(
        c.resolve_aggregated("kimi", "unknown"),
        Err(AggregatedError::UnknownModel { .. })
    ));
}

#[test]
fn validation_rejects_bad_values() {
    let mut map = std::collections::BTreeMap::new();
    map.insert(
        "x".to_string(),
        UpstreamEntry {
            upstream: "ftp://nope".to_string(),
            ..Default::default()
        },
    );
    assert!(
        ResolvedConfig::try_from(Config {
            entries: map,
            ..Default::default()
        })
        .is_err(),
        "非 http(s) 上游必须拒绝"
    );

    let mut map2 = std::collections::BTreeMap::new();
    map2.insert(
        "x".to_string(),
        UpstreamEntry {
            upstream: "https://ok.example.com".to_string(),
            compat: CompatOverrides {
                web_search: Some("bogus".to_string()),
                ..Default::default()
            },
            ..Default::default()
        },
    );
    assert!(ResolvedConfig::try_from(Config {
        entries: map2,
        ..Default::default()
    })
    .is_err());

    let mut map3 = std::collections::BTreeMap::new();
    map3.insert(
        "x".to_string(),
        UpstreamEntry {
            upstream: "https://ok.example.com".to_string(),
            ..Default::default()
        },
    );
    assert!(ResolvedConfig::try_from(Config {
        listen: "no-colon".to_string(),
        entries: map3,
        ..Default::default()
    })
    .is_err());
}

#[test]
fn default_config_path_follows_platform_convention() {
    let path = halcyon_core::config::default_config_path();
    let text = path.to_string_lossy().replace('\\', "/");
    #[cfg(target_os = "macos")]
    assert!(
        text.ends_with("Library/Application Support/CodexSwitch/config.json"),
        "{text}"
    );
    #[cfg(target_os = "windows")]
    assert!(text.ends_with("config.json"), "{text}");
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    assert!(text.ends_with(".config/halcyon/config.json"), "{text}");
}

#[test]
fn json_config_roundtrip() {
    let dir = std::env::temp_dir().join(format!("crs-cfg-json-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.json");
    std::fs::write(
        &path,
        r#"{
  "listen": "127.0.0.1:8788",
  "entries": {
    "zhipu": {
      "display_name": "GLM",
      "enabled": true,
      "upstream": "https://open.bigmodel.cn/api/v1",
      "models": [{ "id": "glm-5" }]
    }
  }
}"#,
    )
    .unwrap();
    let raw = load_json(&path).unwrap();
    let c = ResolvedConfig::try_from(raw).unwrap();
    assert_eq!(c.routes.len(), 1);
    let route = c.route_by_name("zhipu").unwrap();
    assert_eq!(route.display_name, "GLM");
    assert_eq!(route.preset, Preset::Glm);
    assert_eq!(route.models.len(), 1);
    // 未填字段取默认
    assert_eq!(c.log_level, "info");
    assert!(c.orphan_header);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn balance_custom_validation() {
    use halcyon_core::config::{BalanceCfg, CustomSpec, RowSource, RowSpec};
    let mk = |balance: BalanceCfg| {
        let mut map = std::collections::BTreeMap::new();
        map.insert(
            "x".to_string(),
            UpstreamEntry {
                upstream: "https://newapi.example.com/v1".to_string(),
                balance: Some(balance),
                ..Default::default()
            },
        );
        ResolvedConfig::try_from(Config {
            entries: map,
            ..Default::default()
        })
    };
    let good_spec = || CustomSpec {
        sources: vec![RowSource {
            rows_path: Some("data".to_string()),
            row: RowSpec {
                pct: Some("p".to_string()),
                ..Default::default()
            },
            ..Default::default()
        }],
        ..Default::default()
    };
    // template=custom 缺 url → 拒绝
    let r = mk(BalanceCfg {
        template: Some("custom".to_string()),
        custom: Some(good_spec()),
        ..Default::default()
    });
    assert!(r.is_err(), "缺 url 应拒绝");
    // template=custom 缺规则 → 拒绝
    let r = mk(BalanceCfg {
        template: Some("custom".to_string()),
        url: Some("https://newapi.example.com/q".to_string()),
        ..Default::default()
    });
    assert!(r.is_err(), "缺 custom 规则应拒绝");
    // 规则不合法（空 sources）→ 拒绝
    let r = mk(BalanceCfg {
        template: Some("custom".to_string()),
        url: Some("https://newapi.example.com/q".to_string()),
        custom: Some(CustomSpec::default()),
    });
    assert!(r.is_err(), "空 sources 应拒绝");
    // 合法 → 通过
    let r = mk(BalanceCfg {
        template: Some("custom".to_string()),
        url: Some("https://newapi.example.com/q".to_string()),
        custom: Some(good_spec()),
    });
    assert!(r.is_ok(), "合法 custom 应通过：{:?}", r.err());
    // JSON 往返：custom 规则序列化/反序列化保持
    let entry = UpstreamEntry {
        upstream: "https://newapi.example.com/v1".to_string(),
        balance: Some(BalanceCfg {
            template: Some("custom".to_string()),
            url: Some("https://newapi.example.com/q".to_string()),
            custom: Some(good_spec()),
        }),
        ..Default::default()
    };
    let text = serde_json::to_string(&entry).unwrap();
    let back: UpstreamEntry = serde_json::from_str(&text).unwrap();
    assert_eq!(back.balance.unwrap().custom.unwrap().sources.len(), 1);
}

#[test]
fn repo_config_example_is_valid() {
    // 仓库根目录 config.example.json 必须始终通过加载与校验（含 custom 示例入口）；
    // _comment 等注释键应被 serde 忽略，不影响解析。
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../config.example.json");
    let raw = load_json(&path).unwrap_or_else(|e| panic!("示例配置不是合法 JSON：{e}"));
    assert!(
        raw.entries.contains_key("newapi"),
        "示例应保留 custom 样例入口"
    );
    let resolved =
        ResolvedConfig::try_from(raw).unwrap_or_else(|e| panic!("示例配置校验失败：{e}"));
    let newapi = resolved.route_by_name("newapi").unwrap();
    let q = halcyon_core::balance::resolve_query(newapi).expect("newapi 的 custom 规则应可解析");
    // 示例规则等价内置 Kimi 模板：对 Kimi 生产实测形状解析结果应与内置模板一致
    let body = serde_json::json!({
        "limits": [{"detail": {"limit": "100", "used": "21"}, "window": {"duration": 300, "timeUnit": "TIME_UNIT_MINUTE"}}],
        "usage": {"limit": "100", "used": "35"},
        "usages": {
            "limit_5h": {"reset_time": "2026-09-20T22:11:53Z", "used_ratio": 0.209618},
            "limit_7d": {"reset_time": "2026-09-26T15:11:53Z", "used_ratio": 0.354648}
        }
    });
    let rows = halcyon_core::balance::parse_custom(&q.spec, &body).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].label, "5h");
    assert_eq!(rows[0].pct, Some(21));
    assert_eq!(rows[1].label, "周");
    assert_eq!(rows[1].pct, Some(35));
}

#[test]
fn unknown_legacy_fields_are_tolerated() {
    // 兼容：旧配置里的 routes / default_route / update 段被 serde 忽略且不影响纯聚合配置加载
    let cfg: Config = serde_json::from_str(
        r#"{"routes":{},"default_route":null,"update":{"include_prerelease":true}}"#,
    )
    .unwrap();
    let resolved = ResolvedConfig::try_from(cfg).unwrap();
    assert_eq!(resolved.image_slim_threshold_mb, 15);
    assert_eq!(resolved.image_slim_keep_recent, 5);
}
