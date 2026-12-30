//! End-to-end integration test exercising the unified ecosystem coordinator,
//! `sreport::wckey` rollup, and `scontrol`/`sacctmgr` ecosystem formatters.

use purr_cli::scontrol::ecosystem::{
    bbstat_json, format_bbstat, format_power, format_sacctmgr_wckeys, parse_wckey_pairs, power_json,
};
use purr_cli::sreport::Unit;
use purr_cli::sreport::wckey::{WckeyReportKind, render_wckey_report};
use purr_core::acct::wckey::WckeyId;
use purr_core::dynamic_nodes::{DynamicNodeError, DynamicNodeState};
use purr_core::ids::{JobId, NodeIdx};
use purr_core::machine::burst_buffer::{BbError, BbPhase};
use purr_core::machine::ecosystem::{EcosystemConfig, EcosystemCoordinator, RemoteLicenseConfig};
use purr_core::machine::power_save::PowerState;
use purr_core::time::{Span, Time};

#[test]
fn ecosystem_lifecycle_rollup_and_cli_views() -> Result<(), Box<dyn std::error::Error>> {
    let config = EcosystemConfig {
        track_wckey: true,
        def_wckey: Some("general".to_owned()),
        suspend_program: Some("/usr/sbin/slurm-suspend".to_owned()),
        resume_program: Some("/usr/sbin/slurm-resume".to_owned()),
        suspend_time: Some(Span::from_secs(300)),
        resume_timeout: Span::from_secs(60),
        suspend_rate: 10,
        resume_rate: 10,
        burst_buffer_type: Some("burst_buffer/datawarp".to_owned()),
        remote_licenses: vec![RemoteLicenseConfig {
            name: "fluent".to_owned(),
            server: "licdb".to_owned(),
            count: 8,
        }],
    };
    let mut eco = EcosystemCoordinator::from_config(&config, vec!["static0".to_owned()]);

    // 1. Dynamic node lifecycle: static collision refused, busy drain refused, idle remove ok.
    assert!(matches!(
        eco.join_dynamic_node(
            "static0",
            vec!["batch".to_owned()],
            8,
            16_384,
            Time::from_secs(1)
        ),
        Err(DynamicNodeError::InvalidName(_))
    ));
    eco.join_dynamic_node(
        "dyn0",
        vec!["batch".to_owned()],
        16,
        32_768,
        Time::from_secs(2),
    )?;
    eco.activate_dynamic_node("dyn0")?;
    eco.set_dynamic_node_jobs("dyn0", 1)?;
    eco.drain_dynamic_node("dyn0")?;
    assert!(matches!(
        eco.remove_dynamic_node("dyn0"),
        Err(DynamicNodeError::Busy { active_runs: 1, .. })
    ));
    eco.set_dynamic_node_jobs("dyn0", 0)?;
    eco.remove_dynamic_node("dyn0")?;
    assert_eq!(
        eco.dynamic_node("dyn0").map(|n| n.state),
        Some(DynamicNodeState::Evicted)
    );

    // 2. Remote license: starts fail-closed, sync enables admit, disconnect degrades safely.
    assert!(!eco.admit_remote_license(JobId(101), "fluent", 3, Time::from_secs(600)));
    eco.sync_remote_license("fluent", "licdb", 8, Time::from_secs(10));
    assert!(eco.admit_remote_license(JobId(101), "fluent", 3, Time::from_secs(600)));
    assert_eq!(
        eco.reconcile_remote_usage("fluent", "licdb", 8, 4, Time::from_secs(15)),
        1
    );
    eco.mark_remote_license_unreachable("fluent");
    assert_eq!(eco.remote_license_available("fluent"), 0);
    assert_eq!(eco.remote_license_leased("fluent"), 3);

    // 3. Burst buffer: StageOutFailed fences teardown until force=true.
    eco.configure_bb_pool("nvme", 200);
    eco.bb_reserve(JobId(101), "nvme", 120)?;
    eco.bb_begin_stage_in(JobId(101))?;
    eco.bb_finish_stage_in(JobId(101), true)?;
    eco.bb_begin_stage_out(JobId(101))?;
    eco.bb_finish_stage_out(JobId(101), false)?;
    assert_eq!(eco.bb_free_gib("nvme"), 80);
    assert!(matches!(
        eco.bb_teardown(JobId(101), false),
        Err(BbError::InvalidPhase {
            phase: BbPhase::StageOutFailed,
            ..
        })
    ));
    let bb_view = eco.burst_buffer_status();
    let bb_text = format_bbstat(&bb_view, false);
    assert!(bb_text.contains("BurstBufferType=burst_buffer/datawarp"));
    assert!(bb_text.contains("TotalSpace=200G UsedSpace=120G FreeSpace=80G"));
    assert!(bb_text.contains("State=StageOutFailed"));
    assert!(
        bbstat_json(&bb_view, "eco", &["scontrol", "show", "bbstat"]).contains("StageOutFailed")
    );

    eco.bb_teardown(JobId(101), true)?;
    assert_eq!(eco.bb_free_gib("nvme"), 200);

    // Clean burst-buffer completion for job 102.
    eco.bb_reserve(JobId(102), "nvme", 50)?;
    eco.bb_begin_stage_in(JobId(102))?;
    eco.bb_finish_stage_in(JobId(102), true)?;
    eco.bb_begin_stage_out(JobId(102))?;
    eco.bb_finish_stage_out(JobId(102), true)?;
    assert_eq!(eco.bb_free_gib("nvme"), 200);

    // 4. WCKey admission -> completion rollup -> sreport & sacctmgr views.
    eco.track_wckey("alice", "LLM-Train", true)?;
    eco.track_wckey("bob", "llm-train", false)?;
    assert_eq!(
        eco.admit_job_wckey(JobId(101), "alice", None)?.as_deref(),
        Some("llm-train")
    );
    assert_eq!(
        eco.admit_job_wckey(JobId(102), "bob", Some("LLM-Train"))?
            .as_deref(),
        Some("llm-train")
    );
    eco.accrue_completed_job(JobId(101), 3600)?;
    eco.accrue_completed_job(JobId(102), 7200)?;

    let report = render_wckey_report(
        eco.wckeys(),
        "eco",
        WckeyReportKind::SizesByWckey,
        Unit::Hours,
        false,
        Some(false),
    );
    assert_eq!(report, "eco|llm-train|2|3\n");

    let mut opts = parse_wckey_pairs([
        ("", "WithDeleted", false),
        ("format", "wckey,user,jobs,used,deleted", false),
    ])?;
    opts.deleted_ids.push(WckeyId {
        user: "carol".to_owned(),
        name: "archived".to_owned(),
    });
    let members = eco.wckey_members();
    let table_out =
        format_sacctmgr_wckeys(eco.wckeys(), "eco", &members, &opts, true, Some(false))?;
    assert_eq!(
        table_out,
        "WCKey|User|Jobs|Used|Deleted\n\
         llm-train|alice|1|3600|0\n\
         llm-train|bob|1|7200|0\n\
         archived|carol|0|0|1\n"
    );

    // 5. Power save suspend, wake-on-job, resume timeout fault, and scontrol show power.
    eco.register_power_node(NodeIdx(0), "static0", Time::from_secs(0));
    eco.register_power_node(NodeIdx(1), "dyn1", Time::from_secs(0));
    eco.set_node_runs(NodeIdx(0), 1, Time::from_secs(10));
    assert_eq!(
        eco.select_idle_to_suspend(Time::from_secs(300)),
        vec![NodeIdx(1)]
    );
    eco.complete_suspend(NodeIdx(1), true);
    assert_eq!(eco.power_state(NodeIdx(1)), PowerState::Suspended);
    assert_eq!(
        eco.wake_for_job(&[NodeIdx(1)], Time::from_secs(350)),
        vec![NodeIdx(1)]
    );
    assert_eq!(
        eco.handle_resume_timeouts(Time::from_secs(410)),
        vec![NodeIdx(1)]
    );
    let power_view = eco.power_save_status(Time::from_secs(410));
    let power_text = format_power(&power_view, false);
    assert!(power_text.contains("PowerState=SUSPENDED"));
    assert!(power_text.contains("Fault=ResumeTimeout exceeded"));
    assert!(power_text.contains("SuspendRate=10 ResumeRate=10"));
    assert!(power_json(&power_view, "eco", &["scontrol", "show", "power"]).contains("SUSPENDED"));

    Ok(())
}
