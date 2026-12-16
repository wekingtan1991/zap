use super::*;
use std::sync::Barrier;

fn unique_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "zap_app_index_{tag}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn wait_ready(idx: &AppIndex, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if idx.is_ready() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    idx.is_ready()
}

fn wait_until(mut cond: impl FnMut() -> bool, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if cond() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    cond()
}

/// 本机冒烟：AppsFolder 中 AUMID 不带 ! 的经典程序（如 Docker Desktop）
/// 应被收录——回归 2026-11-23 的漏收录修复。依赖本机安装，故 ignore。
#[test]
#[ignore = "机器相关冒烟：cargo test --lib -- --ignored --nocapture"]
fn 收录无感叹号标识的经典程序() {
    let idx = AppIndex::scan(None);
    let hits = idx.search("docker", 8, &HashMap::new());
    assert!(
        hits.iter()
            .any(|i| i.title.eq_ignore_ascii_case("Docker Desktop")),
        "AppsFolder 中的 Docker Desktop 未被收录：{:?}",
        hits.iter().map(|i| &i.title).collect::<Vec<_>>()
    );
}

/// 本机冒烟：后台协调线程在专用线程初始化 COM 一次并完成首扫，
/// shutdown 后线程干净退出（不崩不挂）
#[test]
#[ignore = "机器相关冒烟：cargo test --lib -- --ignored --nocapture"]
fn 真实开始菜单后台首扫与停止冒烟() {
    let cache = std::env::temp_dir().join("zap_app_index_warm_smoke_icons");
    let _ = fs::remove_dir_all(&cache);
    let idx = Arc::new(AppIndex::empty(Some(&cache)));
    assert_eq!(idx.status().state, "warming");
    idx.warm();
    assert!(wait_ready(&idx, Duration::from_secs(15)), "后台首扫应完成");
    let st = idx.status();
    assert_eq!(st.state, "ready");
    assert!(st.entries > 0, "开始菜单 / AppsFolder 应至少有应用");
    idx.shutdown();
    drop(idx);
    let _ = fs::remove_dir_all(&cache);
}

#[test]
fn 卸载器名称识别() {
    assert!(is_uninstaller("卸载豆包"));
    assert!(is_uninstaller("卸载 微信开发者工具"));
    assert!(is_uninstaller("Uninstall"));
    assert!(is_uninstaller("Uninstall Mem Reduct"));
    assert!(!is_uninstaller("豆包"));
    assert!(!is_uninstaller("Mem Reduct"));
}

#[test]
fn 扫描时跳过卸载快捷方式() {
    let dir = unique_dir("walk_test");
    fs::write(dir.join("豆包.lnk"), "").unwrap();
    fs::write(dir.join("卸载豆包.lnk"), "").unwrap();
    fs::write(dir.join("Uninstall.lnk"), "").unwrap();

    let mut out = Vec::new();
    walk_raw(&dir, 0, &mut out);
    let names: Vec<&str> = out.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, vec!["豆包"]);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn 缓存键稳定可复现() {
    let dir = unique_dir("key_test");
    let f = dir.join("a.lnk");
    fs::write(&f, b"x").unwrap();
    let p = f.to_string_lossy().to_string();
    assert_eq!(cache_key(&p), cache_key(&p), "同路径同 mtime 应得同键");
    // 假 lnk（无文件）也能算出键而不 panic
    let _ = cache_key("Z:\\不存在\\bogus.lnk");
    let _ = fs::remove_dir_all(&dir);
}

/// 本机真实开始菜单的图标提取产出观察（CI/无图标环境不适用，故 ignore）。
/// 首扫只查缓存不现场提取：冷提取耗时含后台补齐轮询
#[test]
#[ignore = "机器相关冒烟：cargo test --lib -- --ignored --nocapture"]
fn 真实开始菜单图标提取冒烟() {
    let cache = std::env::temp_dir().join("zap_icon_cache_smoke");
    let _ = fs::remove_dir_all(&cache);
    let t0 = std::time::Instant::now();
    let idx = std::sync::Arc::new(AppIndex::scan(Some(&cache)));
    idx.spawn_icon_backfill();
    // 轮询到「全有图标」或「本轮无新进展」（不可提取的条目就到这里）
    let mut last = idx.stats();
    let (total, with_icon) = loop {
        std::thread::sleep(Duration::from_millis(400));
        let s = idx.stats();
        if s.1 == s.0 || s.1 == last.1 {
            break s;
        }
        last = s;
    };
    let cold = t0.elapsed();
    let t1 = std::time::Instant::now();
    let idx2 = AppIndex::scan(Some(&cache));
    let warm = t1.elapsed();
    let cached = fs::read_dir(&cache).map(|rd| rd.count()).unwrap_or(0);
    println!(
        "图标提取 {with_icon}/{total} 条 · 冷提取（含后台补齐）{cold:?} · 缓存重扫 {warm:?} · 缓存文件 {cached} 个"
    );
    assert!(total > 0, "开始菜单为空？");
    assert_eq!(total, idx2.stats().0);
    drop(idx);
    let _ = fs::remove_dir_all(&cache);
}

#[test]
fn 重扫反映安装与卸载() {
    let dir = unique_dir("rescan_test");
    fs::write(dir.join("豆包.lnk"), "").unwrap();

    let idx = AppIndex::new(vec![dir.clone()], None, false);
    assert_eq!(idx.search("豆包", 5, &HashMap::new()).len(), 1);

    // 模拟新装应用：重扫前搜不到，重扫后可见
    fs::write(dir.join("记事本Plus.lnk"), "").unwrap();
    assert!(idx.search("记事本", 5, &HashMap::new()).is_empty());
    assert!(idx.refresh());
    assert_eq!(idx.search("记事本", 5, &HashMap::new()).len(), 1);

    // 模拟卸载：重扫后消失
    fs::remove_file(dir.join("豆包.lnk")).unwrap();
    assert!(idx.refresh());
    assert!(idx.search("豆包", 5, &HashMap::new()).is_empty());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn 条目id跨重扫稳定() {
    let dir = unique_dir("id_test");
    fs::write(dir.join("豆包.lnk"), "").unwrap();

    let idx = AppIndex::new(vec![dir.clone()], None, false);
    let id1 = idx.search("豆包", 5, &HashMap::new())[0].id.clone();
    fs::write(dir.join("新装.lnk"), "").unwrap();
    assert!(idx.refresh());
    let id2 = idx.search("豆包", 5, &HashMap::new())[0].id.clone();
    assert_eq!(id1, id2, "重扫后同一条目 id 不应漂移");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn 启动次数加权排序() {
    let dir = unique_dir("frec_test");
    fs::write(dir.join("AA.lnk"), "").unwrap();
    fs::write(dir.join("AB.lnk"), "").unwrap();

    let idx = AppIndex::new(vec![dir.clone()], None, false);
    // 同为前缀命中且等长：无统计时按索引序 AA 在前
    let plain = idx.search("a", 5, &HashMap::new());
    assert_eq!(plain[0].title, "AA");

    // 给 AB 记启动后应排前（加分跨得过同档微差）
    let conn = Connection::open_in_memory().unwrap();
    init_stats(&conn);
    let ab = dir.join("AB.lnk").to_string_lossy().to_string();
    for _ in 0..10 {
        record_launch(&conn, &ab);
    }
    let boosted = idx.search("a", 5, &load_launch_counts(&conn));
    assert_eq!(boosted[0].title, "AB", "常用应用应靠前");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn 图标按需传输_条目只带键_索引层按键取回() {
    let dir = unique_dir("iconkey_test");
    let cache = dir.join("icons");
    fs::create_dir_all(&cache).unwrap();
    fs::write(dir.join("AA.lnk"), "").unwrap();
    // 预置磁盘图标缓存（首扫只查缓存不现场提取）：键 = cache_key(lnk 路径)
    let lnk = dir.join("AA.lnk").to_string_lossy().to_string();
    fs::write(
        cache.join(format!("{:016x}.png", cache_key(&lnk))),
        [0u8, 1, 2, 3],
    )
    .unwrap();

    let idx = AppIndex::new(vec![dir.clone()], Some(cache), false);
    let items = idx.search("a", 5, &HashMap::new());
    assert_eq!(items.len(), 1);
    // 条目不再随搜索携带 base64，有图条目只带键（缺图条目维持 None 走角标）
    assert!(items[0].icon.is_none(), "条目不应随搜索传 data URL");
    let key = items[0].icon_key.as_deref().expect("有图条目应带 icon_key");

    // 键回查：十进制串 → data URL；缺失键不返回
    let parsed: u64 = key.parse().unwrap();
    let urls = idx.icon_urls(&[parsed]);
    assert_eq!(urls.len(), 1);
    assert!(urls.get(&parsed).unwrap().starts_with("data:image/png"));
    assert!(idx.icon_urls(&[0]).is_empty(), "缺图标键不返回");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn 最常用应用按启动次数排序且只收启动过的() {
    let dir = unique_dir("top_test");
    fs::write(dir.join("AA.lnk"), "").unwrap();
    fs::write(dir.join("AB.lnk"), "").unwrap();
    fs::write(dir.join("AC.lnk"), "").unwrap();

    let idx = AppIndex::new(vec![dir.clone()], None, false);
    let conn = Connection::open_in_memory().unwrap();
    init_stats(&conn);
    let pa = dir.join("AA.lnk").to_string_lossy().to_string();
    let pb = dir.join("AB.lnk").to_string_lossy().to_string();
    let pc = dir.join("AC.lnk").to_string_lossy().to_string();
    for _ in 0..3 {
        record_launch(&conn, &pb);
    }
    for _ in 0..1 {
        record_launch(&conn, &pa);
    }
    // 按次数降序；从未启动过的 AC 不出现
    let items = idx.top_launch_items(&load_launch_counts(&conn), 4);
    let titles: Vec<&str> = items.iter().map(|i| i.title.as_str()).collect();
    assert_eq!(titles, vec!["AB", "AA"]);
    assert!(items.iter().all(|i| i.kind == "app" && !i.pinned));

    // limit 生效：只取最常用的一条
    for _ in 0..1 {
        record_launch(&conn, &pc);
    }
    let items = idx.top_launch_items(&load_launch_counts(&conn), 1);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].title, "AB");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn 重扫清理孤儿图标缓存() {
    let dir = unique_dir("prune_apps");
    let cache = unique_dir("prune_cache");
    fs::write(dir.join("豆包.lnk"), "").unwrap();

    let idx = AppIndex::new(vec![dir.clone()], Some(cache.clone()), false);
    assert_eq!(idx.stats().0, 1);

    // 造一个不属于任何应用的孤儿缓存文件（.png 与 .fail 都要清理）
    let orphan_png = cache.join("deadbeef.png");
    let orphan_fail = cache.join("deadbeef.fail");
    fs::write(&orphan_png, b"junk").unwrap();
    fs::write(&orphan_fail, b"1 9999999999999").unwrap();

    // 卸载后重扫：目录为空 → 所有缓存文件都是孤儿
    fs::remove_file(dir.join("豆包.lnk")).unwrap();
    assert!(idx.refresh());
    assert!(!orphan_png.exists(), "孤儿图标缓存应被清理");
    assert!(!orphan_fail.exists(), "孤儿失败标记应被清理");

    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&cache);
}

/// 调度器：连续 100 次无变化「呼出时刻」不产生任何扫描动作（全量/增量都不跑），
/// 到 5 分钟才触发一次全量兜底
#[test]
fn 调度器百次无变化呼出不触发全量扫描() {
    let base = Instant::now();
    let mut scheduler = Scheduler::new(base);
    for i in 1..=100u64 {
        let now = base + Duration::from_millis(i * 500);
        assert_eq!(
            scheduler.take_action(now, false),
            None,
            "无事件无到期项时不应触发扫描（第 {i} 次）"
        );
        assert!(!scheduler.next_wait(now, false).is_zero());
    }
    assert_eq!(
        scheduler.take_action(base + FULL_REFRESH_INTERVAL, false),
        Some(CoordAction::FullRefresh),
        "低频全量兜底到期"
    );
}

/// 调度器：监听事件 300ms 去抖合并；不健康时 10s 低频增量兜底；到点全量优先
#[test]
fn 调度器事件去抖与不健康兜底节奏() {
    let base = Instant::now();
    let ms = |t: u64| base + Duration::from_millis(t);
    let mut scheduler = Scheduler::new(base);
    scheduler.on_watch_event(ms(1_000));
    scheduler.on_watch_event(ms(1_100));
    assert_eq!(scheduler.take_action(ms(1_299), false), None);
    assert_eq!(
        scheduler.take_action(ms(1_300), false),
        Some(CoordAction::Reconcile)
    );
    // 下一轮事件：去抖后增量
    scheduler.on_watch_event(ms(2_000));
    assert_eq!(
        scheduler.take_action(ms(2_300), false),
        Some(CoordAction::Reconcile)
    );
    // 监听健康：期间不触发兜底
    assert_eq!(scheduler.take_action(ms(15_000), false), None);
    // 监听不健康：距上次开始菜单扫描（2300ms）满 10s 触发增量兜底
    assert_eq!(scheduler.take_action(ms(12_299), true), None);
    assert_eq!(
        scheduler.take_action(ms(12_300), true),
        Some(CoordAction::Reconcile)
    );
    assert_eq!(scheduler.take_action(ms(22_299), true), None);
    assert_eq!(
        scheduler.take_action(ms(22_300), true),
        Some(CoordAction::Reconcile)
    );
    assert_eq!(
        scheduler.take_action(ms(300_000), true),
        Some(CoordAction::FullRefresh)
    );
}

/// 无变化对账：不触发全量、不重算拼音、不清理孤儿缓存；变化后才清理
#[test]
fn 无变化对账不触发全量与不清理孤儿() {
    let dir = unique_dir("noop_reconcile_apps");
    let cache = unique_dir("noop_reconcile_cache");
    fs::write(dir.join("豆包.lnk"), "").unwrap();

    let idx = AppIndex::new(vec![dir.clone()], Some(cache.clone()), false);
    let initial = idx.counts();
    assert_eq!(initial.full_scans, 1);
    assert_eq!(initial.reconciles, 0);
    let forms0 = idx.forms_computed_count();
    assert_eq!(forms0, 1, "首扫只对应用名算一次拼音");

    let orphan_png = cache.join("deadbeef.png");
    let orphan_fail = cache.join("deadbeef.fail");
    fs::write(&orphan_png, b"junk").unwrap();
    fs::write(&orphan_fail, b"1 9999999999999").unwrap();

    for _ in 0..100 {
        assert!(!idx.reconcile_start_menu(), "无变化对账应返回未变化");
    }
    let after = idx.counts();
    assert_eq!(after.full_scans, initial.full_scans, "不应触发全量扫描");
    assert_eq!(after.reconciles, 100);
    assert_eq!(after.prune_runs, initial.prune_runs, "无变化不清理缓存");
    assert_eq!(idx.forms_computed_count(), forms0, "无变化不重算拼音");
    assert!(orphan_png.exists() && orphan_fail.exists());
    assert_eq!(idx.stats().0, 1);

    // 卸载后才清理孤儿（.png / .fail 都清）
    fs::remove_file(dir.join("豆包.lnk")).unwrap();
    assert!(idx.reconcile_start_menu());
    assert_eq!(idx.stats().0, 0);
    assert!(!orphan_png.exists(), "变化后应清理孤儿图标缓存");
    assert!(!orphan_fail.exists(), "变化后应清理孤儿失败标记");
    assert_eq!(idx.counts().prune_runs, initial.prune_runs + 1);

    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&cache);
}

/// 后台首扫 warming → ready；空目录也必须转 ready（前端不应永远「索引中」）
#[test]
fn 就绪状态warming转ready且空目录亦然() {
    let dir = unique_dir("warm_apps");
    fs::write(dir.join("豆包.lnk"), "").unwrap();
    let idx = Arc::new(AppIndex::empty_for_test(vec![dir.clone()], None, false));
    assert_eq!(
        idx.status(),
        IndexStatus {
            state: "warming",
            entries: 0
        }
    );
    idx.warm();
    assert!(wait_ready(&idx, Duration::from_secs(2)), "首扫应完成");
    let st = idx.status();
    assert_eq!(st.state, "ready");
    assert_eq!(st.entries, 1);
    assert_eq!(idx.search("豆包", 5, &HashMap::new()).len(), 1);
    idx.shutdown();
    drop(idx);

    let empty = unique_dir("warm_empty");
    let idx2 = Arc::new(AppIndex::empty_for_test(vec![empty.clone()], None, false));
    assert_eq!(idx2.status().state, "warming");
    idx2.warm();
    assert!(wait_ready(&idx2, Duration::from_secs(2)), "空索引也应就绪");
    assert_eq!(
        idx2.status(),
        IndexStatus {
            state: "ready",
            entries: 0
        }
    );
    idx2.shutdown();
    drop(idx2);
    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&empty);
}

/// 端到端：目录监听捕获新增/删除 → 去抖后增量对账（2s 内可搜到/消失）→
/// 不触发全量重扫，旧应用拼音不重算
#[test]
fn 监听事件去抖后增量反映新增删除且不重算旧拼音() {
    let dir = unique_dir("watch_incremental_apps");
    let cache = unique_dir("watch_incremental_cache");
    fs::write(dir.join("豆包.lnk"), "").unwrap();
    let idx = Arc::new(AppIndex::empty_for_test(
        vec![dir.clone()],
        Some(cache.clone()),
        false,
    ));
    idx.warm();
    assert!(wait_ready(&idx, Duration::from_secs(2)), "首扫应完成");
    assert_eq!(idx.search("豆包", 5, &HashMap::new()).len(), 1);
    let initial = idx.counts();
    assert_eq!(initial.full_scans, 1);
    let forms0 = idx.forms_computed_count();
    // 等监听线程完成打开（RDCW 打开前发生的变化无法捕获）
    std::thread::sleep(Duration::from_millis(300));

    let add_at = Instant::now();
    fs::write(dir.join("记事本Plus.lnk"), "").unwrap();
    let added = wait_until(
        || !idx.search("记事本", 5, &HashMap::new()).is_empty(),
        Duration::from_secs(2),
    );
    assert!(
        added,
        "新增 .lnk 应在监听 + 去抖内（2s）可搜到，实际 {:?}",
        add_at.elapsed()
    );
    assert!(
        idx.is_ready() && idx.counts().full_scans == 1,
        "增量对账不应触发全量扫描"
    );
    assert!(idx.counts().reconciles >= 1);
    assert_eq!(
        idx.forms_computed_count(),
        forms0 + 1,
        "只应计算新应用名的拼音，旧应用不重算"
    );

    let del_at = Instant::now();
    fs::remove_file(dir.join("豆包.lnk")).unwrap();
    let removed = wait_until(
        || idx.search("豆包", 5, &HashMap::new()).is_empty(),
        Duration::from_secs(2),
    );
    assert!(
        removed,
        "删除 .lnk 应在监听 + 去抖内（2s）消失，实际 {:?}",
        del_at.elapsed()
    );
    assert_eq!(idx.counts().full_scans, 1, "删除同样走增量对账");
    assert_eq!(
        idx.forms_computed_count(),
        forms0 + 1,
        "删除与复用旧条目都不应重算拼音"
    );

    idx.shutdown();
    drop(idx);
    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&cache);
}

/// 刷新（昂贵遍历/构建已完成、发布前暂停）期间搜索仍读旧快照，
/// 200 次搜索无锁等待 >5ms
#[test]
fn 刷新期间搜索不被写锁阻塞() {
    let dir = unique_dir("search_during_refresh");
    for i in 0..100 {
        fs::write(dir.join(format!("App{i:03}.lnk")), "").unwrap();
    }
    let idx = Arc::new(AppIndex::new(vec![dir.clone()], None, false));
    let gate = Arc::new(PublishPause {
        entered: Barrier::new(2),
        release: Barrier::new(2),
    });
    idx.set_publish_pause(Some(gate.clone()));
    fs::write(dir.join("AppNew.lnk"), "").unwrap();
    let refresh_idx = idx.clone();
    let handle = std::thread::spawn(move || refresh_idx.refresh());
    gate.entered.wait();
    // 此刻刷新已做完遍历与条目构建、尚未发布：不得持有 entries/icons 写锁
    let mut max = Duration::ZERO;
    for _ in 0..200 {
        let t0 = Instant::now();
        let hits = idx.search("app", 8, &HashMap::new());
        let dt = t0.elapsed();
        if dt > max {
            max = dt;
        }
        assert_eq!(hits.len(), 8);
        assert!(
            hits.iter().all(|h| h.title != "AppNew"),
            "刷新发布前搜索应读旧索引快照"
        );
    }
    assert!(
        max < Duration::from_millis(5),
        "刷新期间 200 次搜索无锁等待应 <5ms，实测最大 {max:?}"
    );
    gate.release.wait();
    assert!(handle.join().unwrap(), "刷新应完成");
    idx.set_publish_pause(None);
    assert_eq!(
        idx.search("appnew", 5, &HashMap::new()).len(),
        1,
        "发布后新条目可见"
    );
    let _ = fs::remove_dir_all(&dir);
}

/// 图标失败负缓存：指数退避、封顶、跨会话持久化；退避期内 backfill 跳过且
/// 不改写标记（失败键不每次启动重试）
#[test]
fn 图标失败负缓存与指数退避跨会话生效() {
    let dir = unique_dir("negcache");
    let cache = dir.join("cache");
    fs::create_dir_all(&cache).unwrap();
    let key = 42u64;
    assert!(can_try_icon_at(&cache, key, 1_000));
    let next1 = record_icon_failure_at(&cache, key, 1_000, 1_000, 5_000);
    assert_eq!(next1, 2_000);
    assert_eq!(read_icon_failure(&cache, key), Some((1, 2_000)));
    assert!(!can_try_icon_at(&cache, key, 1_999));
    assert!(can_try_icon_at(&cache, key, 2_000));
    // 指数退避：2s、4s、封顶 5s
    let next2 = record_icon_failure_at(&cache, key, 2_000, 1_000, 5_000);
    assert_eq!(next2, 4_000);
    assert_eq!(read_icon_failure(&cache, key), Some((2, 4_000)));
    let next3 = record_icon_failure_at(&cache, key, 4_000, 1_000, 5_000);
    assert_eq!(next3, 8_000);
    let next4 = record_icon_failure_at(&cache, key, 8_000, 1_000, 5_000);
    assert_eq!(next4, 13_000);
    assert_eq!(icon_retry_delay(1, 1_000, 5_000), 1_000);
    assert_eq!(icon_retry_delay(2, 1_000, 5_000), 2_000);
    assert_eq!(icon_retry_delay(3, 1_000, 5_000), 4_000);
    assert_eq!(icon_retry_delay(4, 1_000, 5_000), 5_000);
    assert_eq!(icon_retry_delay(100, 1_000, 5_000), 5_000);
    // 损坏标记：视为无标记允许重试，失败后从 1 开始重建
    fs::write(icon_fail_path(&cache, key), "garbage").unwrap();
    assert!(can_try_icon_at(&cache, key, 9_999));
    assert_eq!(read_icon_failure(&cache, key), None);
    let next5 = record_icon_failure_at(&cache, key, 9_999, 1_000, 5_000);
    assert_eq!(next5, 10_999);
    assert_eq!(read_icon_failure(&cache, key), Some((1, 10_999)));

    // 重启场景：索引启动前已存在未来重试标记 → backfill 直接跳过且不重写
    let apps = dir.join("apps");
    fs::create_dir_all(&apps).unwrap();
    fs::write(apps.join("坏图标.lnk"), "").unwrap();
    let app_cache = dir.join("icons_cache");
    fs::create_dir_all(&app_cache).unwrap();
    let lnk = apps.join("坏图标.lnk").to_string_lossy().to_string();
    let app_key = cache_key(&lnk);
    let now = unix_ms();
    let next = record_icon_failure_at(
        &app_cache,
        app_key,
        now,
        ICON_RETRY_BASE_MS,
        ICON_RETRY_MAX_MS,
    );
    assert!(next > now);
    let marker_before = fs::read_to_string(icon_fail_path(&app_cache, app_key)).unwrap();
    let idx = AppIndex::new(vec![apps.clone()], Some(app_cache.clone()), false);
    assert_eq!(idx.stats(), (1, 0));
    idx.icon_backfill_pass();
    assert_eq!(idx.stats(), (1, 0), "退避期内不应重试提取");
    assert_eq!(
        fs::read_to_string(icon_fail_path(&app_cache, app_key)).unwrap(),
        marker_before,
        "退避期内失败标记不应被改写"
    );

    let _ = fs::remove_dir_all(&dir);
}
