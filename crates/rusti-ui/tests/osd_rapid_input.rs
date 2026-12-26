use rusti_core::control::OsdAction;
use rusti_services::{AudioState, BacklightState, ServicesState};
use rusti_ui::{
    OsdDomain, OsdPayload, OsdSessionState, OsdVisibility, ProgressPlan, TickStep,
    osd_action_domain, osd_action_to_service_command, project_osd_payload,
};

fn services_with_audio(volume_percent: u16, muted: bool, mic_muted: bool) -> ServicesState {
    ServicesState {
        audio: Some(AudioState {
            default_sink: "stub-sink".to_owned(),
            volume_percent,
            muted,
            mic_muted: Some(mic_muted),
            sinks: Vec::new(),
            streams: Vec::new(),
        }),
        ..ServicesState::default()
    }
}

fn services_with_backlight(percent: u8) -> ServicesState {
    ServicesState {
        backlight: Some(BacklightState {
            device: "intel_backlight".to_owned(),
            raw: u32::from(percent) * 10,
            max: 1000,
            percent,
        }),
        ..ServicesState::default()
    }
}

#[test]
fn rapid_volume_burst_direction_changes_and_mute_settle_on_latest_value() {
    let mut session = OsdSessionState::new();
    assert_eq!(session.visibility(), OsdVisibility::Hidden);
    assert!(!session.tick_active());

    // Initial upward burst: 30% -> 45% -> 60%
    let p1 = project_osd_payload(
        OsdAction::VolumeUp,
        &services_with_audio(30, false, false),
        100,
    );
    let plan1 = session.plan_show(Some(OsdAction::VolumeUp), &p1, 150);
    assert!(plan1.reopening);
    let gen1 = match plan1.progress {
        ProgressPlan::Animate {
            from,
            to,
            duration_ms,
            generation,
        } => {
            assert_eq!(from, 0.0);
            assert!((to - 0.30).abs() < 1e-9);
            assert_eq!(duration_ms, 150);
            generation
        }
        other => panic!("expected Animate on initial volume show, got {other:?}"),
    };
    assert!(session.tick_active());

    // Advance midway through first animation, then reverse direction rapidly.
    let mid = match session.advance_tick(gen1, 75, true, true) {
        TickStep::Continue(val) => val,
        other => panic!("expected Continue midway, got {other:?}"),
    };
    assert!(mid > 0.15 && mid < 0.30);

    let p2 = project_osd_payload(
        OsdAction::VolumeDown,
        &services_with_audio(20, false, false),
        100,
    );
    let plan2 = session.plan_show(Some(OsdAction::VolumeDown), &p2, 150);
    assert!(!plan2.reopening);
    let gen2 = match plan2.progress {
        ProgressPlan::Animate {
            from,
            to,
            generation,
            ..
        } => {
            assert!((from - mid).abs() < 1e-9);
            assert!((to - 0.20).abs() < 1e-9);
            assert_ne!(generation, gen1);
            generation
        }
        other => panic!("expected Animate on direction change, got {other:?}"),
    };

    // Stale callback from superseded generation must be ignored immediately.
    assert_eq!(
        session.advance_tick(gen1, 150, true, true),
        TickStep::Ignore
    );
    assert!(session.tick_active());

    // Mute toggles fraction to 0.0, then unmute restores 75%.
    let p_mute = project_osd_payload(
        OsdAction::VolumeMute,
        &services_with_audio(75, true, false),
        100,
    );
    let plan_mute = session.plan_show(Some(OsdAction::VolumeMute), &p_mute, 150);
    let gen_mute = match plan_mute.progress {
        ProgressPlan::Animate { to, generation, .. } => {
            assert_eq!(to, 0.0);
            assert_ne!(generation, gen2);
            generation
        }
        other => panic!("expected Animate to 0.0 on mute, got {other:?}"),
    };
    assert_eq!(
        session.advance_tick(gen_mute, 150, true, true),
        TickStep::Finish(0.0)
    );
    assert!(!session.tick_active());

    let p_unmute = project_osd_payload(
        OsdAction::VolumeMute,
        &services_with_audio(75, false, false),
        100,
    );
    let plan_unmute = session.plan_show(Some(OsdAction::VolumeMute), &p_unmute, 150);
    let gen_unmute = match plan_unmute.progress {
        ProgressPlan::Animate {
            from,
            to,
            generation,
            ..
        } => {
            assert_eq!(from, 0.0);
            assert!((to - 0.75).abs() < 1e-9);
            generation
        }
        other => panic!("expected Animate to 0.75 on unmute, got {other:?}"),
    };
    assert_eq!(
        session.advance_tick(gen_unmute, 150, true, true),
        TickStep::Finish(0.75)
    );
    assert_eq!(session.displayed_fraction(), Some(0.75));
    assert!(!session.tick_active());
}

#[test]
fn dismissal_and_reopening_mid_exit_stop_and_replace_frame_callbacks_cleanly() {
    let mut session = OsdSessionState::new();
    let p1 = project_osd_payload(
        OsdAction::VolumeUp,
        &services_with_audio(60, false, false),
        100,
    );
    let plan1 = session.plan_show(Some(OsdAction::VolumeUp), &p1, 150);
    let gen1 = match plan1.progress {
        ProgressPlan::Animate { generation, .. } => generation,
        other => panic!("expected Animate, got {other:?}"),
    };
    assert!(session.tick_active());

    // Begin exit transition while tick callback is still active:
    // tick must stop immediately, displayed level snaps to final target, and active_action clears.
    assert_eq!(session.begin_dismiss(120), OsdVisibility::Leaving);
    assert!(!session.tick_active());
    assert_eq!(session.active_action(), None);
    assert_eq!(session.displayed_fraction(), Some(0.60));
    assert_eq!(
        session.advance_tick(gen1, 100, true, true),
        TickStep::Ignore
    );

    // Reopen during Leaving: cancels exit, marks reopening=true (even though window was not Hidden),
    // and keeps smooth same-domain progress origin from 0.60 -> 0.55.
    let p2 = project_osd_payload(
        OsdAction::VolumeDown,
        &services_with_audio(55, false, false),
        100,
    );
    let plan2 = session.plan_show(Some(OsdAction::VolumeDown), &p2, 150);
    assert!(plan2.reopening);
    assert_eq!(session.visibility(), OsdVisibility::Visible);
    assert_eq!(session.active_action(), Some(OsdAction::VolumeDown));
    let gen2 = match plan2.progress {
        ProgressPlan::Animate {
            from,
            to,
            generation,
            ..
        } => {
            assert!((from - 0.60).abs() < 1e-9);
            assert!((to - 0.55).abs() < 1e-9);
            generation
        }
        other => panic!("expected Animate on reopen during Leaving, got {other:?}"),
    };

    // A stale finish_hide call from the superseded exit timer must be ignored while Visible.
    assert!(!session.finish_hide());
    assert_eq!(session.visibility(), OsdVisibility::Visible);
    assert!(session.tick_active());

    assert_eq!(
        session.advance_tick(gen2, 150, true, true),
        TickStep::Finish(0.55)
    );
    assert!(!session.tick_active());

    // Full dismissal -> Hidden clears all state and leaves zero frame callbacks active.
    assert_eq!(session.begin_dismiss(120), OsdVisibility::Leaving);
    assert!(session.finish_hide());
    assert_eq!(session.visibility(), OsdVisibility::Hidden);
    assert_eq!(session.active_action(), None);
    assert_eq!(session.active_domain(), None);
    assert_eq!(session.displayed_fraction(), None);
    assert!(!session.tick_active());

    // Reopen after full hide starts fresh from 0.0.
    let p3 = project_osd_payload(
        OsdAction::VolumeUp,
        &services_with_audio(80, false, false),
        100,
    );
    let plan3 = session.plan_show(Some(OsdAction::VolumeUp), &p3, 150);
    assert!(plan3.reopening);
    assert!(matches!(
        plan3.progress,
        ProgressPlan::Animate { from, to, .. } if from == 0.0 && (to - 0.80).abs() < 1e-9
    ));
}

#[test]
fn cross_domain_switches_do_not_bleed_previous_progress_or_leave_ticks() {
    let mut session = OsdSessionState::new();
    assert_eq!(
        osd_action_domain(OsdAction::VolumeUp),
        OsdDomain::AudioOutput
    );
    assert_eq!(osd_action_domain(OsdAction::MicMute), OsdDomain::Microphone);
    assert_eq!(
        osd_action_domain(OsdAction::BrightnessDown),
        OsdDomain::Backlight
    );

    // Show volume at 90% and settle.
    let p_vol = project_osd_payload(
        OsdAction::VolumeUp,
        &services_with_audio(90, false, false),
        100,
    );
    let plan_vol = session.plan_show(Some(OsdAction::VolumeUp), &p_vol, 150);
    let gen_vol = match plan_vol.progress {
        ProgressPlan::Animate { generation, .. } => generation,
        other => panic!("expected Animate, got {other:?}"),
    };
    assert_eq!(
        session.advance_tick(gen_vol, 150, true, true),
        TickStep::Finish(0.90)
    );

    // Switch directly to brightness at 25%: must start from 0.0, NOT 0.90.
    let p_bl = project_osd_payload(OsdAction::BrightnessDown, &services_with_backlight(25), 100);
    let plan_bl = session.plan_show(Some(OsdAction::BrightnessDown), &p_bl, 150);
    assert_eq!(session.active_domain(), Some(OsdDomain::Backlight));
    let gen_bl = match plan_bl.progress {
        ProgressPlan::Animate {
            from,
            to,
            generation,
            ..
        } => {
            assert_eq!(from, 0.0);
            assert!((to - 0.25).abs() < 1e-9);
            generation
        }
        other => panic!("expected Animate from 0.0 on domain switch, got {other:?}"),
    };
    assert!(session.tick_active());

    // Switch to MicMute while brightness animation is running: hides progress bar and stops tick.
    let p_mic = project_osd_payload(
        OsdAction::MicMute,
        &services_with_audio(90, false, true),
        100,
    );
    let plan_mic = session.plan_show(Some(OsdAction::MicMute), &p_mic, 150);
    assert_eq!(plan_mic.progress, ProgressPlan::Hide);
    assert!(!session.tick_active());
    assert_eq!(
        session.advance_tick(gen_bl, 100, true, true),
        TickStep::Ignore
    );
}

#[test]
fn reduced_motion_unmap_nan_and_force_hide_never_leave_frame_callbacks_active() {
    let mut session = OsdSessionState::new();

    // With duration_ms == 0 (reduced motion), updates snap immediately with zero ticks.
    let p1 = project_osd_payload(OsdAction::BrightnessUp, &services_with_backlight(45), 100);
    let plan1 = session.plan_show(Some(OsdAction::BrightnessUp), &p1, 0);
    assert_eq!(plan1.progress, ProgressPlan::Snap(0.45));
    assert!(!session.tick_active());
    assert_eq!(session.begin_dismiss(0), OsdVisibility::Hidden);
    assert!(!session.tick_active());

    // Start an animated show, then disable motion mid-flight via sync_reduced_motion.
    let p2 = project_osd_payload(OsdAction::BrightnessUp, &services_with_backlight(70), 100);
    let plan2 = session.plan_show(Some(OsdAction::BrightnessUp), &p2, 150);
    let gen2 = match plan2.progress {
        ProgressPlan::Animate { generation, .. } => generation,
        other => panic!("expected Animate, got {other:?}"),
    };
    assert!(session.tick_active());
    let (snap, hide_now) = session.sync_reduced_motion(false);
    assert_eq!(snap, Some(0.70));
    assert!(!hide_now);
    assert!(!session.tick_active());
    assert_eq!(
        session.advance_tick(gen2, 50, false, true),
        TickStep::Ignore
    );

    // Disabling motion while in Leaving hides immediately and clears state.
    assert_eq!(session.begin_dismiss(120), OsdVisibility::Leaving);
    assert_eq!(session.sync_reduced_motion(false), (None, true));
    assert_eq!(session.visibility(), OsdVisibility::Hidden);
    assert!(!session.tick_active());

    // Direct on_surface_unmapped cancels an active tick generation immediately.
    let p3 = project_osd_payload(OsdAction::BrightnessDown, &services_with_backlight(40), 100);
    let plan3 = session.plan_show(Some(OsdAction::BrightnessDown), &p3, 150);
    let gen3 = match plan3.progress {
        ProgressPlan::Animate { generation, .. } => generation,
        other => panic!("expected Animate, got {other:?}"),
    };
    assert!(session.tick_active());
    session.on_surface_unmapped();
    assert!(!session.tick_active());
    assert_eq!(session.advance_tick(gen3, 25, true, true), TickStep::Ignore);

    // Unmapped flag on advance_tick also terminates immediately on target.
    let p4 = project_osd_payload(OsdAction::BrightnessDown, &services_with_backlight(35), 100);
    let plan4 = session.plan_show(Some(OsdAction::BrightnessDown), &p4, 150);
    let gen4 = match plan4.progress {
        ProgressPlan::Animate { generation, .. } => generation,
        other => panic!("expected Animate, got {other:?}"),
    };
    assert_eq!(
        session.advance_tick(gen4, 25, true, false),
        TickStep::Finish(0.35)
    );
    assert!(!session.tick_active());

    // Non-finite fractions (e.g. NaN) never propagate into progress plans.
    let nan_payload = OsdPayload {
        icon_name: "audio-volume-muted-symbolic".to_owned(),
        label: "0%".to_owned(),
        fraction: Some(f64::NAN),
        muted: false,
    };
    let plan_nan = session.plan_show(None, &nan_payload, 150);
    assert_eq!(plan_nan.progress, ProgressPlan::Snap(0.0));
    assert_eq!(session.displayed_fraction(), Some(0.0));
    assert!(!session.tick_active());

    // force_hide cancels active animation and resets everything cleanly.
    let p5 = project_osd_payload(
        OsdAction::VolumeUp,
        &services_with_audio(85, false, false),
        100,
    );
    let _ = session.plan_show(Some(OsdAction::VolumeUp), &p5, 150);
    assert!(session.tick_active());
    session.force_hide();
    assert_eq!(session.visibility(), OsdVisibility::Hidden);
    assert!(!session.tick_active());
    assert_eq!(session.active_action(), None);
    assert_eq!(session.displayed_fraction(), None);

    // Command mapping sanity for rapid step clamping.
    let cmd = osd_action_to_service_command(OsdAction::BrightnessDown, 5, 5);
    assert_eq!(cmd, rusti_services::ServiceCommand::AdjustBrightness(-5));
}
