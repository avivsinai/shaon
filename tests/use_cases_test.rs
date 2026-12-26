use jiff::civil::{date, Date};
use shaon::core::{
    AttendanceChange, AttendanceProvider, AttendanceSource, AttendanceType, FixTarget,
    MonthCalendar, ProviderError, WriteDay, WriteMode, WritePreview,
};
use shaon::use_cases::{
    auto_fill, build_overview, fill_range, fix_day as run_fix_day, resolve_attendance_type,
    AutoFillOptions, FillRangeOptions, SuggestedActionPlan,
};
use std::collections::BTreeMap;

struct OverviewProvider;

#[async_trait::async_trait]
impl AttendanceProvider for OverviewProvider {
    async fn identity(&mut self) -> Result<shaon::core::UserIdentity, ProviderError> {
        Ok(shaon::core::UserIdentity {
            user_id: "u-1".to_string(),
            employee_id: "e-1".to_string(),
            display_name: "Overview User".to_string(),
            is_manager: false,
        })
    }

    async fn month_calendar(&mut self, month: Date) -> Result<MonthCalendar, ProviderError> {
        Ok(MonthCalendar {
            month,
            employee_id: "e-1".to_string(),
            days: vec![
                shaon::core::CalendarDay {
                    date: Date::new(2026, 4, 6).unwrap(),
                    day_name: "Sun".to_string(),
                    has_error: true,
                    error_message: Some("missing report".to_string()),
                    entry_time: None,
                    exit_time: None,
                    attendance_type: Some("work day".to_string()),
                    total_hours: None,
                    source: shaon::core::AttendanceSource::UserReported,
                },
                shaon::core::CalendarDay {
                    date: Date::new(2026, 4, 7).unwrap(),
                    day_name: "Mon".to_string(),
                    has_error: false,
                    error_message: None,
                    entry_time: None,
                    exit_time: None,
                    attendance_type: None,
                    total_hours: None,
                    source: Default::default(),
                },
                shaon::core::CalendarDay {
                    date: Date::new(2026, 4, 8).unwrap(),
                    day_name: "Tue".to_string(),
                    has_error: false,
                    error_message: None,
                    entry_time: Some("09:00".to_string()),
                    exit_time: Some("18:00".to_string()),
                    attendance_type: Some("work day".to_string()),
                    total_hours: Some("09:00".to_string()),
                    source: shaon::core::AttendanceSource::UserReported,
                },
            ],
        })
    }

    async fn attendance_types(&mut self) -> Result<Vec<AttendanceType>, ProviderError> {
        Ok(vec![AttendanceType {
            code: "0".to_string(),
            name_he: "יום עבודה".to_string(),
            name_en: Some("work day".to_string()),
        }])
    }

    async fn fix_targets(&mut self, _month: Date) -> Result<Vec<FixTarget>, ProviderError> {
        Ok(vec![FixTarget {
            date: Date::new(2026, 4, 6).unwrap(),
            issue_kind: Some("missing".to_string()),
            provider_ref: "report-1:63".to_string(),
            metadata: BTreeMap::from([
                ("report_id".to_string(), "report-1".to_string()),
                ("error_type".to_string(), "63".to_string()),
            ]),
        }])
    }

    async fn submit_day(
        &mut self,
        _change: &AttendanceChange,
        _mode: WriteMode,
    ) -> Result<WritePreview, ProviderError> {
        unreachable!("submit_day is not used by overview")
    }

    async fn fix_day(
        &mut self,
        _target: &FixTarget,
        _change: &AttendanceChange,
        _mode: WriteMode,
    ) -> Result<WritePreview, ProviderError> {
        unreachable!("fix_day is not used by overview")
    }
}

#[tokio::test]
async fn overview_is_planned_from_provider_traits() {
    let mut provider = OverviewProvider;
    let month = Date::new(2026, 4, 1).unwrap();
    let today = Date::new(2026, 4, 10).unwrap();

    let overview = build_overview(&mut provider, month, today)
        .await
        .expect("overview");

    assert_eq!(overview.identity.display_name, "Overview User");
    assert_eq!(overview.summary.total_work_days, 3);
    assert_eq!(overview.summary.reported, 2);
    assert_eq!(overview.summary.errors, 1);
    assert_eq!(overview.summary.missing, 1);
    assert_eq!(overview.attendance_types.len(), 1);
    assert_eq!(overview.error_days.len(), 1);
    assert_eq!(
        overview.error_days[0]
            .fix_targets
            .first()
            .and_then(|target| target.metadata.get("report_id"))
            .map(String::as_str),
        Some("report-1")
    );
    assert_eq!(overview.missing_days, vec![Date::new(2026, 4, 7).unwrap()]);
    assert!(matches!(
        overview.suggested_actions[0],
        SuggestedActionPlan::FixErrors { count: 1, .. }
    ));
    assert_eq!(
        overview.suggested_actions[1],
        SuggestedActionPlan::FillMissing {
            month,
            dates: overview.missing_days.clone(),
            max_days: None,
        }
    );
}

struct RecordingProvider {
    calendar: MonthCalendar,
    submissions: Vec<(AttendanceChange, WriteMode)>,
    fixes: Vec<(FixTarget, AttendanceChange, WriteMode)>,
}

impl RecordingProvider {
    fn new(calendar: MonthCalendar) -> Self {
        Self {
            calendar,
            submissions: Vec::new(),
            fixes: Vec::new(),
        }
    }
}

#[async_trait::async_trait]
impl AttendanceProvider for RecordingProvider {
    async fn identity(&mut self) -> Result<shaon::core::UserIdentity, ProviderError> {
        Ok(shaon::core::UserIdentity {
            user_id: "u-2".to_string(),
            employee_id: self.calendar.employee_id.clone(),
            display_name: "Recorder".to_string(),
            is_manager: false,
        })
    }

    async fn month_calendar(&mut self, _month: Date) -> Result<MonthCalendar, ProviderError> {
        Ok(self.calendar.clone())
    }

    async fn attendance_types(&mut self) -> Result<Vec<AttendanceType>, ProviderError> {
        Ok(vec![AttendanceType {
            code: "120".to_string(),
            name_he: String::new(),
            name_en: Some("work from home".to_string()),
        }])
    }

    async fn fix_targets(&mut self, _month: Date) -> Result<Vec<FixTarget>, ProviderError> {
        Ok(Vec::new())
    }

    async fn submit_day(
        &mut self,
        change: &AttendanceChange,
        mode: WriteMode,
    ) -> Result<WritePreview, ProviderError> {
        self.submissions.push((change.clone(), mode));
        Ok(WritePreview {
            executed: matches!(mode, WriteMode::Execute),
            summary: format!("submit {}", change.date),
            day: WriteDay::default(),
            provider_debug: None,
        })
    }

    async fn fix_day(
        &mut self,
        target: &FixTarget,
        change: &AttendanceChange,
        mode: WriteMode,
    ) -> Result<WritePreview, ProviderError> {
        self.fixes.push((target.clone(), change.clone(), mode));
        Ok(WritePreview {
            executed: matches!(mode, WriteMode::Execute),
            summary: format!("fix {}", change.date),
            day: WriteDay::default(),
            provider_debug: None,
        })
    }
}

#[tokio::test]
async fn resolve_attendance_type_accepts_only_a_listed_type() {
    let mut provider = RecordingProvider::new(MonthCalendar {
        month: date(2026, 4, 1),
        employee_id: "e-2".to_string(),
        days: Vec::new(),
    });

    let listed = resolve_attendance_type(&mut provider, Some("120"))
        .await
        .expect("listed code")
        .expect("a type");
    assert_eq!(listed.code, "120");

    for requested in ["999", ""] {
        let result = resolve_attendance_type(&mut provider, Some(requested)).await;
        assert_eq!(
            result.as_ref().err().map(|err| &*err.code),
            Some("unknown_attendance_type"),
            "type {requested:?} is not in the list but gave {result:?}"
        );
        assert!(result.unwrap_err().message.contains("120"));
    }
}

#[tokio::test]
async fn fill_range_submits_each_non_weekend_day_via_provider() {
    let day = |date: Date, source| shaon::core::CalendarDay {
        date,
        day_name: String::new(),
        has_error: false,
        error_message: None,
        entry_time: None,
        exit_time: None,
        attendance_type: None,
        total_hours: None,
        source,
    };
    let vacation = shaon::core::CalendarDay {
        attendance_type: Some("vacation".to_string()),
        ..day(date(2026, 4, 13), AttendanceSource::UserReported)
    };
    // The month view shows only the error of a half-reported day, not its stored entry.
    let missing_exit = shaon::core::CalendarDay {
        has_error: true,
        error_message: Some("missing exit".to_string()),
        ..day(date(2026, 4, 14), AttendanceSource::Unreported)
    };
    let calendar = MonthCalendar {
        month: Date::new(2026, 4, 1).unwrap(),
        employee_id: "e-2".to_string(),
        days: vec![
            day(date(2026, 4, 9), AttendanceSource::Unreported),
            day(date(2026, 4, 12), AttendanceSource::SystemAutoFill),
            vacation.clone(),
            missing_exit.clone(),
        ],
    };
    let mut provider = RecordingProvider::new(calendar);

    let result = fill_range(
        &mut provider,
        Date::new(2026, 4, 9).unwrap(),
        Date::new(2026, 4, 14).unwrap(),
        FillRangeOptions {
            attendance_type_code: None,
            hours: Some(("09:00".to_string(), "18:00".to_string())),
            project: None,
            include_weekends: false,
            replace_reported: false,
            mode: WriteMode::DryRun,
        },
    )
    .await
    .expect("fill range");

    assert_eq!(result.skipped, [vacation, missing_exit]);
    assert_eq!(result.previews.len(), 2);
    assert_eq!(provider.submissions.len(), 2);
    assert_eq!(
        provider.submissions[0].0.date,
        Date::new(2026, 4, 9).unwrap()
    );
    assert_eq!(
        provider.submissions[1].0.date,
        Date::new(2026, 4, 12).unwrap()
    );
    assert!(provider.submissions[0].0.use_default_attendance_type);
    assert_eq!(
        provider.submissions[0].0.entry_time.as_deref(),
        Some("09:00")
    );
    assert_eq!(
        provider.submissions[0].0.exit_time.as_deref(),
        Some("18:00")
    );
    assert!(provider.submissions[0].0.clear_comment);
}

#[tokio::test]
async fn fill_range_keeps_sunday_and_skips_friday_and_saturday_across_years() {
    for (from, to, expected) in [
        (
            date(2026, 12, 31),
            date(2027, 1, 3),
            vec![date(2026, 12, 31), date(2027, 1, 3)],
        ),
        (date(9999, 12, 30), Date::MAX, vec![date(9999, 12, 30)]),
    ] {
        let mut provider = RecordingProvider::new(MonthCalendar {
            month: from,
            employee_id: "e-2".to_string(),
            days: Vec::new(),
        });
        fill_range(
            &mut provider,
            from,
            to,
            FillRangeOptions {
                attendance_type_code: Some("0".to_string()),
                hours: None,
                project: None,
                include_weekends: false,
                replace_reported: true,
                mode: WriteMode::DryRun,
            },
        )
        .await
        .expect("fill range");

        let days: Vec<Date> = provider.submissions.iter().map(|(c, _)| c.date).collect();
        assert_eq!(days, expected);
    }
}

#[tokio::test]
async fn fix_day_routes_target_and_change_through_provider() {
    let calendar = MonthCalendar {
        month: Date::new(2026, 4, 1).unwrap(),
        employee_id: "e-2".to_string(),
        days: Vec::new(),
    };
    let mut provider = RecordingProvider::new(calendar);
    let target = FixTarget {
        date: Date::new(2026, 4, 6).unwrap(),
        issue_kind: Some("missing".to_string()),
        provider_ref: "report-1:63".to_string(),
        metadata: BTreeMap::from([
            ("report_id".to_string(), "report-1".to_string()),
            ("error_type".to_string(), "63".to_string()),
        ]),
    };

    let preview = run_fix_day(
        &mut provider,
        &target,
        Some("0".to_string()),
        None,
        None,
        WriteMode::DryRun,
    )
    .await
    .expect("fix day");

    assert!(!preview.executed);
    assert_eq!(provider.fixes.len(), 1);
    assert_eq!(provider.fixes[0].0.provider_ref, "report-1:63");
    assert_eq!(
        provider.fixes[0].1.attendance_type_code.as_deref(),
        Some("0")
    );
}

#[tokio::test]
async fn auto_fill_only_targets_missing_days_and_respects_safety_cap() {
    let month = Date::new(2026, 4, 1).unwrap();
    let calendar = MonthCalendar {
        month,
        employee_id: "e-2".to_string(),
        days: vec![
            shaon::core::CalendarDay {
                date: Date::new(2026, 4, 6).unwrap(),
                day_name: "Sun".to_string(),
                has_error: false,
                error_message: None,
                entry_time: None,
                exit_time: None,
                attendance_type: None,
                total_hours: None,
                source: Default::default(),
            },
            shaon::core::CalendarDay {
                date: Date::new(2026, 4, 7).unwrap(),
                day_name: "Mon".to_string(),
                has_error: true,
                error_message: Some("error".to_string()),
                entry_time: None,
                exit_time: None,
                attendance_type: None,
                total_hours: None,
                source: Default::default(),
            },
            shaon::core::CalendarDay {
                date: Date::new(2026, 4, 8).unwrap(),
                day_name: "Tue".to_string(),
                has_error: false,
                error_message: None,
                entry_time: Some("09:00".to_string()),
                exit_time: None,
                attendance_type: None,
                total_hours: None,
                source: Default::default(),
            },
            shaon::core::CalendarDay {
                date: Date::new(2026, 4, 10).unwrap(),
                day_name: "Fri".to_string(),
                has_error: false,
                error_message: None,
                entry_time: None,
                exit_time: None,
                attendance_type: None,
                total_hours: None,
                source: Default::default(),
            },
            shaon::core::CalendarDay {
                date: Date::new(2026, 4, 13).unwrap(),
                day_name: "Mon".to_string(),
                has_error: false,
                error_message: None,
                entry_time: None,
                exit_time: None,
                attendance_type: None,
                total_hours: None,
                source: Default::default(),
            },
        ],
    };
    let mut provider = RecordingProvider::new(calendar.clone());

    let result = auto_fill(
        &mut provider,
        &calendar,
        AutoFillOptions {
            type_code: Some("0".to_string()),
            type_display: "work day".to_string(),
            hours: None,
            project: None,
            include_weekends: false,
            mode: WriteMode::DryRun,
            max_days: 10,
            today: Date::new(2026, 4, 10).unwrap(),
        },
    )
    .await
    .expect("auto fill");

    assert_eq!(result.summary.total_candidates, 1);
    assert_eq!(result.summary.skipped, 4);
    assert_eq!(provider.submissions.len(), 0);

    let err = auto_fill(
        &mut provider,
        &calendar,
        AutoFillOptions {
            type_code: Some("0".to_string()),
            type_display: "work day".to_string(),
            hours: None,
            project: None,
            include_weekends: false,
            mode: WriteMode::Execute,
            max_days: 0,
            today: Date::new(2026, 4, 10).unwrap(),
        },
    )
    .await
    .expect_err("safety cap");

    assert_eq!(err.code, "auto_fill_limit_exceeded");
}

struct TwoFactorOverviewProvider {
    fail_types_with_2fa: bool,
    fail_fix_targets_with_2fa: bool,
    fix_targets_called: bool,
}

#[async_trait::async_trait]
impl AttendanceProvider for TwoFactorOverviewProvider {
    async fn identity(&mut self) -> Result<shaon::core::UserIdentity, ProviderError> {
        Ok(shaon::core::UserIdentity {
            user_id: "u-1".to_string(),
            employee_id: "e-1".to_string(),
            display_name: "Test User".to_string(),
            is_manager: false,
        })
    }

    async fn month_calendar(&mut self, month: Date) -> Result<MonthCalendar, ProviderError> {
        Ok(MonthCalendar {
            month,
            employee_id: "e-1".to_string(),
            days: Vec::new(),
        })
    }

    async fn attendance_types(&mut self) -> Result<Vec<AttendanceType>, ProviderError> {
        if self.fail_types_with_2fa {
            Err(ProviderError::new(
                "two_factor_required",
                "Two-factor verification required.",
            ))
        } else {
            Err(ProviderError::new(
                "attendance_types_failed",
                "transient failure",
            ))
        }
    }

    async fn fix_targets(&mut self, _month: Date) -> Result<Vec<FixTarget>, ProviderError> {
        self.fix_targets_called = true;
        if self.fail_fix_targets_with_2fa {
            Err(ProviderError::new(
                "two_factor_required",
                "Two-factor verification required.",
            ))
        } else {
            Ok(Vec::new())
        }
    }

    async fn submit_day(
        &mut self,
        _change: &AttendanceChange,
        _mode: WriteMode,
    ) -> Result<WritePreview, ProviderError> {
        unreachable!()
    }

    async fn fix_day(
        &mut self,
        _target: &FixTarget,
        _change: &AttendanceChange,
        _mode: WriteMode,
    ) -> Result<WritePreview, ProviderError> {
        unreachable!()
    }
}

#[tokio::test]
async fn build_overview_propagates_two_factor_from_types_and_stops_before_fix_targets() {
    let mut provider = TwoFactorOverviewProvider {
        fail_types_with_2fa: true,
        fail_fix_targets_with_2fa: false,
        fix_targets_called: false,
    };
    let month = Date::new(2026, 4, 1).unwrap();
    let today = Date::new(2026, 4, 10).unwrap();

    let err = build_overview(&mut provider, month, today)
        .await
        .expect_err("2FA from attendance_types must propagate");

    assert_eq!(err.code, "two_factor_required");
    assert!(
        !provider.fix_targets_called,
        "build_overview must stop before calling fix_targets when attendance_types requires 2FA"
    );
}

#[tokio::test]
async fn build_overview_propagates_two_factor_from_fix_targets() {
    let mut provider = TwoFactorOverviewProvider {
        fail_types_with_2fa: false,
        fail_fix_targets_with_2fa: true,
        fix_targets_called: false,
    };
    let month = Date::new(2026, 4, 1).unwrap();
    let today = Date::new(2026, 4, 10).unwrap();

    let err = build_overview(&mut provider, month, today)
        .await
        .expect_err("2FA from fix_targets must propagate");

    assert_eq!(err.code, "two_factor_required");
    assert!(provider.fix_targets_called);
}

#[tokio::test]
async fn overview_warns_when_the_attendance_types_are_unavailable() {
    let mut provider = TwoFactorOverviewProvider {
        fail_types_with_2fa: false,
        fail_fix_targets_with_2fa: false,
        fix_targets_called: false,
    };

    let overview = build_overview(&mut provider, date(2026, 4, 1), date(2026, 4, 10))
        .await
        .expect("overview without types");

    let warnings: Vec<_> = overview.warnings.iter().map(|w| &*w.code).collect();
    assert_eq!(warnings, ["attendance_types_failed"]);
    assert!(overview.warnings[0].message.contains("transient failure"));
}

struct PartialTwoFactorSubmitProvider {
    fail_after: usize,
    submitted: Vec<Date>,
}

#[async_trait::async_trait]
impl AttendanceProvider for PartialTwoFactorSubmitProvider {
    async fn identity(&mut self) -> Result<shaon::core::UserIdentity, ProviderError> {
        unreachable!()
    }

    async fn month_calendar(&mut self, _month: Date) -> Result<MonthCalendar, ProviderError> {
        unreachable!()
    }

    async fn attendance_types(&mut self) -> Result<Vec<AttendanceType>, ProviderError> {
        unreachable!()
    }

    async fn fix_targets(&mut self, _month: Date) -> Result<Vec<FixTarget>, ProviderError> {
        unreachable!()
    }

    async fn submit_day(
        &mut self,
        change: &AttendanceChange,
        mode: WriteMode,
    ) -> Result<WritePreview, ProviderError> {
        if self.submitted.len() >= self.fail_after {
            return Err(ProviderError::new(
                "two_factor_required",
                "Two-factor verification (SMS) required.",
            )
            .with_details(serde_json::json!({
                "verification_method": "sms",
                "save_browser_offered": true,
            })));
        }
        self.submitted.push(change.date);
        Ok(WritePreview {
            executed: mode.should_execute(),
            summary: format!("submitted {}", change.date),
            day: WriteDay::default(),
            provider_debug: None,
        })
    }

    async fn fix_day(
        &mut self,
        _target: &FixTarget,
        _change: &AttendanceChange,
        _mode: WriteMode,
    ) -> Result<WritePreview, ProviderError> {
        unreachable!()
    }
}

#[tokio::test]
async fn auto_fill_reports_completed_days_when_stopped_for_two_factor() {
    let calendar = MonthCalendar {
        month: Date::new(2026, 4, 1).unwrap(),
        employee_id: "e-1".to_string(),
        days: vec![
            shaon::core::CalendarDay {
                date: Date::new(2026, 4, 5).unwrap(),
                day_name: "Sun".to_string(),
                has_error: false,
                error_message: None,
                entry_time: None,
                exit_time: None,
                attendance_type: None,
                total_hours: None,
                source: Default::default(),
            },
            shaon::core::CalendarDay {
                date: Date::new(2026, 4, 6).unwrap(),
                day_name: "Mon".to_string(),
                has_error: false,
                error_message: None,
                entry_time: None,
                exit_time: None,
                attendance_type: None,
                total_hours: None,
                source: Default::default(),
            },
            shaon::core::CalendarDay {
                date: Date::new(2026, 4, 7).unwrap(),
                day_name: "Tue".to_string(),
                has_error: false,
                error_message: None,
                entry_time: None,
                exit_time: None,
                attendance_type: None,
                total_hours: None,
                source: Default::default(),
            },
        ],
    };

    let mut provider = PartialTwoFactorSubmitProvider {
        fail_after: 1,
        submitted: Vec::new(),
    };

    let err = auto_fill(
        &mut provider,
        &calendar,
        AutoFillOptions {
            type_code: Some("0".to_string()),
            type_display: "work day".to_string(),
            hours: Some(("09:00".to_string(), "18:00".to_string())),
            project: None,
            include_weekends: false,
            mode: WriteMode::Execute,
            max_days: 10,
            today: Date::new(2026, 4, 10).unwrap(),
        },
    )
    .await
    .expect_err("auto_fill must stop on two_factor_required");

    assert_eq!(err.code, "two_factor_required");
    assert_eq!(provider.submitted, vec![Date::new(2026, 4, 5).unwrap()]);
    assert!(
        err.message.contains("2026-04-05"),
        "error message should list already-written day: {}",
        err.message
    );
    assert!(
        err.message.contains("2026-04-06"),
        "error message should note where MFA stopped: {}",
        err.message
    );

    let details = err.details.expect("details present");
    assert_eq!(details["verification_method"], "sms");
    assert_eq!(details["stopped_before_date"], "2026-04-06 Mon");
    let completed = details["completed_days"]
        .as_array()
        .expect("completed_days array");
    assert_eq!(completed.len(), 1);
    assert_eq!(completed[0]["date"], "2026-04-05 Sun");
    assert_eq!(completed[0]["status"], "success");
    assert_eq!(
        details["failed_days"]
            .as_array()
            .expect("failed_days array")
            .len(),
        0
    );
}

struct FailureThenTwoFactorSubmitProvider {
    calls: usize,
}

#[async_trait::async_trait]
impl AttendanceProvider for FailureThenTwoFactorSubmitProvider {
    async fn identity(&mut self) -> Result<shaon::core::UserIdentity, ProviderError> {
        unreachable!()
    }

    async fn month_calendar(&mut self, _month: Date) -> Result<MonthCalendar, ProviderError> {
        unreachable!()
    }

    async fn attendance_types(&mut self) -> Result<Vec<AttendanceType>, ProviderError> {
        unreachable!()
    }

    async fn fix_targets(&mut self, _month: Date) -> Result<Vec<FixTarget>, ProviderError> {
        unreachable!()
    }

    async fn submit_day(
        &mut self,
        _change: &AttendanceChange,
        _mode: WriteMode,
    ) -> Result<WritePreview, ProviderError> {
        self.calls += 1;
        if self.calls == 1 {
            Err(ProviderError::new(
                "attendance_submit_outcome_unknown",
                "async write outcome unknown: empty delta",
            ))
        } else {
            Err(ProviderError::new(
                "two_factor_required",
                "Two-factor verification (SMS) required.",
            ))
        }
    }

    async fn fix_day(
        &mut self,
        _target: &FixTarget,
        _change: &AttendanceChange,
        _mode: WriteMode,
    ) -> Result<WritePreview, ProviderError> {
        unreachable!()
    }
}

#[tokio::test]
async fn auto_fill_stops_on_unknown_save_outcome_with_progress_details() {
    let calendar = MonthCalendar {
        month: Date::new(2026, 4, 1).unwrap(),
        employee_id: "e-1".to_string(),
        days: vec![
            shaon::core::CalendarDay {
                date: Date::new(2026, 4, 5).unwrap(),
                day_name: "Sun".to_string(),
                has_error: false,
                error_message: None,
                entry_time: None,
                exit_time: None,
                attendance_type: None,
                total_hours: None,
                source: Default::default(),
            },
            shaon::core::CalendarDay {
                date: Date::new(2026, 4, 6).unwrap(),
                day_name: "Mon".to_string(),
                has_error: false,
                error_message: None,
                entry_time: None,
                exit_time: None,
                attendance_type: None,
                total_hours: None,
                source: Default::default(),
            },
        ],
    };

    let mut provider = FailureThenTwoFactorSubmitProvider { calls: 0 };
    let err = auto_fill(
        &mut provider,
        &calendar,
        AutoFillOptions {
            type_code: Some("0".to_string()),
            type_display: "work day".to_string(),
            hours: None,
            project: None,
            include_weekends: false,
            mode: WriteMode::Execute,
            max_days: 10,
            today: Date::new(2026, 4, 10).unwrap(),
        },
    )
    .await
    .expect_err("auto_fill must stop when a save outcome is unknown");

    assert_eq!(err.code, "attendance_submit_outcome_unknown");
    assert_eq!(provider.calls, 1, "auto_fill must not submit another day");
    assert!(err.message.contains("2026-04-05"));
    assert_eq!(err.message.matches("outcome unknown").count(), 1, "{err}");
    let details = err.details.expect("unknown save must include progress");
    assert_eq!(details["completed_days"].as_array().unwrap().len(), 0);
    assert_eq!(details["stopped_before_date"], "2026-04-06 Mon");
    let failed = details["failed_days"]
        .as_array()
        .expect("failed_days array");
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0]["date"], "2026-04-05 Sun");
    assert_eq!(failed[0]["status"], "failed");
    assert!(failed[0]["error"]
        .as_str()
        .unwrap()
        .contains("outcome unknown"));
}

#[tokio::test]
async fn auto_fill_dry_run_with_project_validates_and_fails_fast() {
    struct ProjectDryRunProvider {
        calendar: MonthCalendar,
        calls: usize,
        fail_message: Option<String>,
    }

    #[async_trait::async_trait]
    impl AttendanceProvider for ProjectDryRunProvider {
        async fn identity(&mut self) -> Result<shaon::core::UserIdentity, ProviderError> {
            unreachable!()
        }
        async fn month_calendar(&mut self, _month: Date) -> Result<MonthCalendar, ProviderError> {
            Ok(self.calendar.clone())
        }
        async fn attendance_types(&mut self) -> Result<Vec<AttendanceType>, ProviderError> {
            Ok(Vec::new())
        }
        async fn fix_targets(&mut self, _month: Date) -> Result<Vec<FixTarget>, ProviderError> {
            Ok(Vec::new())
        }
        async fn submit_day(
            &mut self,
            change: &AttendanceChange,
            mode: WriteMode,
        ) -> Result<WritePreview, ProviderError> {
            self.calls += 1;
            if let Some(msg) = &self.fail_message {
                return Err(ProviderError::new("attendance_submit_failed", msg.clone()));
            }
            Ok(WritePreview {
                executed: matches!(mode, WriteMode::Execute),
                summary: format!("dry run {}", change.date),
                day: WriteDay::default(),
                provider_debug: Some(serde_json::json!({
                    "project": "1001 - alpha",
                    "project_id": "1001",
                })),
            })
        }
        async fn fix_day(
            &mut self,
            _target: &FixTarget,
            _change: &AttendanceChange,
            _mode: WriteMode,
        ) -> Result<WritePreview, ProviderError> {
            unreachable!()
        }
    }

    let calendar = MonthCalendar {
        month: Date::new(2026, 4, 1).unwrap(),
        employee_id: "e-4".to_string(),
        days: vec![
            shaon::core::CalendarDay {
                date: Date::new(2026, 4, 5).unwrap(),
                day_name: "Sun".to_string(),
                has_error: false,
                error_message: None,
                entry_time: None,
                exit_time: None,
                attendance_type: None,
                total_hours: None,
                source: shaon::core::AttendanceSource::Unreported,
            },
            shaon::core::CalendarDay {
                date: Date::new(2026, 4, 6).unwrap(),
                day_name: "Mon".to_string(),
                has_error: false,
                error_message: None,
                entry_time: None,
                exit_time: None,
                attendance_type: None,
                total_hours: None,
                source: shaon::core::AttendanceSource::Unreported,
            },
        ],
    };

    // Success case: resolves project name into AutoFillDayResult
    let mut ok_provider = ProjectDryRunProvider {
        calendar: calendar.clone(),
        calls: 0,
        fail_message: None,
    };
    let result = auto_fill(
        &mut ok_provider,
        &calendar,
        AutoFillOptions {
            type_code: Some("120".to_string()),
            type_display: "work from home".to_string(),
            hours: Some(("09:00".to_string(), "18:00".to_string())),
            project: Some("alpha".to_string()),
            include_weekends: false,
            mode: WriteMode::DryRun,
            max_days: 10,
            today: Date::new(2026, 4, 10).unwrap(),
        },
    )
    .await
    .expect("dry run with valid project");
    assert_eq!(ok_provider.calls, 2);
    assert_eq!(result.filled[0].project.as_deref(), Some("1001 - alpha"));
    assert_eq!(result.filled[1].project.as_deref(), Some("1001 - alpha"));

    // Failure case: fails fast on the first day instead of calling submit_day for every day
    let mut failing_provider = ProjectDryRunProvider {
        calendar: calendar.clone(),
        calls: 0,
        fail_message: Some("No project found matching 'bad'.".to_string()),
    };
    let err = auto_fill(
        &mut failing_provider,
        &calendar,
        AutoFillOptions {
            type_code: Some("120".to_string()),
            type_display: "work from home".to_string(),
            hours: Some(("09:00".to_string(), "18:00".to_string())),
            project: Some("bad".to_string()),
            include_weekends: false,
            mode: WriteMode::DryRun,
            max_days: 10,
            today: Date::new(2026, 4, 10).unwrap(),
        },
    )
    .await
    .expect_err("dry run with bad project must fail fast");
    assert_eq!(failing_provider.calls, 1);
    assert!(err.message.contains("No project found"));
}

#[tokio::test]
async fn fill_range_with_project_preflights_pins_id_and_reports_committed_days_on_execute_error() {
    struct RangeProjectProvider {
        preflight_fail_on: Option<Date>,
        execute_fail_on: Option<Date>,
        seen: Vec<(Date, WriteMode, Option<String>)>,
    }

    #[async_trait::async_trait]
    impl AttendanceProvider for RangeProjectProvider {
        async fn identity(&mut self) -> Result<shaon::core::UserIdentity, ProviderError> {
            unreachable!()
        }
        async fn month_calendar(&mut self, _month: Date) -> Result<MonthCalendar, ProviderError> {
            unreachable!()
        }
        async fn attendance_types(&mut self) -> Result<Vec<AttendanceType>, ProviderError> {
            Ok(Vec::new())
        }
        async fn fix_targets(&mut self, _month: Date) -> Result<Vec<FixTarget>, ProviderError> {
            Ok(Vec::new())
        }
        async fn submit_day(
            &mut self,
            change: &AttendanceChange,
            mode: WriteMode,
        ) -> Result<WritePreview, ProviderError> {
            self.seen.push((change.date, mode, change.project.clone()));
            if matches!(mode, WriteMode::DryRun) && self.preflight_fail_on == Some(change.date) {
                return Err(ProviderError::new(
                    "attendance_submit_failed",
                    "missing project picker",
                ));
            }
            if matches!(mode, WriteMode::Execute) && self.execute_fail_on == Some(change.date) {
                return Err(ProviderError::new(
                    "attendance_submit_failed",
                    "server rejected second day",
                ));
            }
            Ok(WritePreview {
                executed: matches!(mode, WriteMode::Execute),
                summary: format!("submit {}", change.date),
                day: WriteDay::default(),
                provider_debug: Some(serde_json::json!({
                    "project": "1001 - alpha",
                    "project_id": "1001",
                })),
            })
        }
        async fn fix_day(
            &mut self,
            _target: &FixTarget,
            _change: &AttendanceChange,
            _mode: WriteMode,
        ) -> Result<WritePreview, ProviderError> {
            unreachable!()
        }
    }

    let day1 = Date::new(2026, 4, 5).unwrap();
    let day2 = Date::new(2026, 4, 6).unwrap();

    // 1. Preflight failure on day 2 aborts before ANY WriteMode::Execute call
    let mut preflight_fail = RangeProjectProvider {
        preflight_fail_on: Some(day2),
        execute_fail_on: None,
        seen: Vec::new(),
    };
    let err = fill_range(
        &mut preflight_fail,
        day1,
        day2,
        FillRangeOptions {
            attendance_type_code: Some("120".to_string()),
            hours: Some(("09:00".to_string(), "18:00".to_string())),
            project: Some("alpha".to_string()),
            include_weekends: false,
            replace_reported: true,
            mode: WriteMode::Execute,
        },
    )
    .await
    .expect_err("preflight failure must abort before writes");
    assert!(err.message.contains("missing project picker"));
    assert!(
        preflight_fail
            .seen
            .iter()
            .all(|(_, mode, _)| matches!(mode, WriteMode::DryRun)),
        "no Execute calls allowed when preflight fails"
    );
    // Day 2 preflight already used the pinned canonical ID "1001"
    assert_eq!(preflight_fail.seen[1].2.as_deref(), Some("1001"));

    // 2. Execute failure on day 2 after day 1 committed reports exact committed_days
    let mut exec_fail = RangeProjectProvider {
        preflight_fail_on: None,
        execute_fail_on: Some(day2),
        seen: Vec::new(),
    };
    let err = fill_range(
        &mut exec_fail,
        day1,
        day2,
        FillRangeOptions {
            attendance_type_code: Some("120".to_string()),
            hours: Some(("09:00".to_string(), "18:00".to_string())),
            project: Some("alpha".to_string()),
            include_weekends: false,
            replace_reported: true,
            mode: WriteMode::Execute,
        },
    )
    .await
    .expect_err("mid-range execute failure must report committed days");
    assert!(err.message.contains("2026-04-05"));
    assert!(err.message.contains("2026-04-06"));
    let details = err
        .details
        .as_ref()
        .expect("structured details on mid-range error");
    assert_eq!(details["completed_days"].as_array().unwrap().len(), 1);
    assert_eq!(details["completed_days"][0], "2026-04-05");
    assert_eq!(details["failed_date"], "2026-04-06");
    // Both execute calls used the pinned canonical ID "1001"
    let exec_projects: Vec<Option<&str>> = exec_fail
        .seen
        .iter()
        .filter(|(_, mode, _)| matches!(mode, WriteMode::Execute))
        .map(|(_, _, p)| p.as_deref())
        .collect();
    assert_eq!(exec_projects, vec![Some("1001"), Some("1001")]);

    // 3. Preview missing project_id must fail with missing_project_id (both DryRun and Execute)
    let mut missing_id_provider = RecordingProvider::new(MonthCalendar {
        month: Date::new(2026, 4, 1).unwrap(),
        employee_id: "e-5".to_string(),
        days: Vec::new(),
    });
    let err = fill_range(
        &mut missing_id_provider,
        day1,
        day1,
        FillRangeOptions {
            attendance_type_code: Some("120".to_string()),
            hours: Some(("09:00".to_string(), "18:00".to_string())),
            project: Some("alpha".to_string()),
            include_weekends: false,
            replace_reported: true,
            mode: WriteMode::DryRun,
        },
    )
    .await
    .expect_err("missing project_id on preview must fail");
    assert_eq!(err.code, "missing_project_id");
}
