use diskdrift_core::testutil::TestDir;
#[cfg(unix)]
use diskdrift_platform::elevation::manual_authorization_instructions;
use diskdrift_platform::elevation::{
    ElevationAvailability, ElevationConsent, ElevationError, ElevationLaunch, ElevationLauncher,
    ElevationPoll, ElevationRequest, default_elevation_launcher, poll_result,
};
use std::path::PathBuf;
use std::time::Duration;

fn request() -> ElevationRequest {
    ElevationRequest {
        executable: PathBuf::from("/usr/local/bin/diskdrift"),
        store_path: PathBuf::from("/tmp/diskdrift-store"),
        session_id: "0123456789abcdef0123456789abcdef".into(),
        session_path: PathBuf::from("/tmp/diskdrift-store/helper/session.json"),
        result_path: PathBuf::from("/tmp/diskdrift-store/helper/result.json"),
    }
}

struct MockLauncher {
    availability: ElevationAvailability,
    outcome: Result<ElevationLaunch, ElevationError>,
}

impl ElevationLauncher for MockLauncher {
    fn availability(&self) -> ElevationAvailability {
        self.availability.clone()
    }

    fn launch(
        &self,
        _request: &ElevationRequest,
        _consent: ElevationConsent,
        _is_cancelled: &dyn Fn() -> bool,
    ) -> Result<ElevationLaunch, ElevationError> {
        self.outcome.clone()
    }
}

#[test]
fn launcher_boundary_carries_each_authorization_outcome() {
    let cases = [
        (Ok(ElevationLaunch::Accepted), ElevationLaunch::Accepted),
        (Ok(ElevationLaunch::Declined), ElevationLaunch::Declined),
        (Ok(ElevationLaunch::Cancelled), ElevationLaunch::Cancelled),
        (
            Ok(ElevationLaunch::ExternalAuthorizationRequired {
                instructions: "run this manually".into(),
            }),
            ElevationLaunch::ExternalAuthorizationRequired {
                instructions: "run this manually".into(),
            },
        ),
    ];

    for (outcome, expected) in cases {
        let launcher = MockLauncher {
            availability: ElevationAvailability::PromptPerScan,
            outcome,
        };
        assert_eq!(
            launcher
                .launch(&request(), ElevationConsent::Accepted, &|| false)
                .unwrap(),
            expected
        );
    }

    let launcher = MockLauncher {
        availability: ElevationAvailability::Unavailable {
            reason: "not supported".into(),
        },
        outcome: Err(ElevationError::Failed("authorization failed".into())),
    };
    assert_eq!(
        launcher.availability(),
        ElevationAvailability::Unavailable {
            reason: "not supported".into(),
        }
    );
    assert_eq!(
        launcher
            .launch(&request(), ElevationConsent::Accepted, &|| false)
            .unwrap_err(),
        ElevationError::Failed("authorization failed".into())
    );
}

#[cfg(not(windows))]
#[test]
fn unix_default_launcher_only_offers_external_authorization() {
    let launcher = default_elevation_launcher();

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    assert_eq!(
        launcher.availability(),
        ElevationAvailability::ExternalAuthorizationRequired
    );
    #[cfg(unix)]
    {
        let request = request();
        assert_eq!(
            launcher
                .launch(&request, ElevationConsent::Accepted, &|| false)
                .unwrap(),
            ElevationLaunch::ExternalAuthorizationRequired {
                instructions: manual_authorization_instructions(&request),
            }
        );
        assert!(!request.session_path.exists());
        assert!(!request.result_path.exists());
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    assert!(matches!(
        launcher.availability(),
        ElevationAvailability::Unavailable { .. }
    ));
}

#[cfg(unix)]
#[test]
fn manual_instructions_are_explicit_and_do_not_run_a_command() {
    let text = manual_authorization_instructions(&request());

    assert!(text.contains("sudo"));
    assert!(text.contains("/usr/local/bin/diskdrift"));
    assert!(text.contains("--db /tmp/diskdrift-store"));
    assert!(text.contains("helper 0123456789abcdef0123456789abcdef"));
    assert!(!text.contains("AuthorizationExecuteWithPrivileges"));
}

#[test]
fn result_polling_reports_ready_and_cancellation_without_writing() {
    let dir = TestDir::new("elevation-poll");
    let result = dir.path().join("result.json");
    let header = b"{\"kind\":\"header\",\"protocolVersion\":4}\n";
    let record = b"{\"kind\":\"record\",\"depth\":0}\n";
    let footer = b"{\"kind\":\"footer\",\"counts\":{},\"complete\":true}\n";
    std::fs::write(&result, [&header[..], record, footer].concat()).unwrap();
    assert_eq!(
        poll_result(&result, Duration::ZERO, Duration::ZERO, &|| false).unwrap(),
        ElevationPoll::Ready
    );
    let failed = b"{\"kind\":\"failed\",\"reason\":\"record limit 2 reached\"}\n";
    std::fs::write(&result, [&header[..], record, failed].concat()).unwrap();
    assert_eq!(
        poll_result(&result, Duration::ZERO, Duration::ZERO, &|| false).unwrap(),
        ElevationPoll::Ready
    );
    // A v3 suffix, a footer without its newline, or a record ending in the
    // marker text are not complete results.
    for bytes in [
        br#"{"x":1,"complete":true}"#.to_vec(),
        [&header[..], record, &footer[..footer.len() - 1]].concat(),
        [&header[..], b"{\"kind\":\"record\",\"complete\":true}\n"].concat(),
    ] {
        std::fs::write(&result, bytes).unwrap();
        assert_eq!(
            poll_result(&result, Duration::ZERO, Duration::ZERO, &|| false).unwrap(),
            ElevationPoll::TimedOut
        );
    }
    std::fs::write(&result, [&header[..], record].concat()).unwrap();
    let before = std::fs::metadata(&result).unwrap();
    assert_eq!(
        poll_result(&result, Duration::ZERO, Duration::ZERO, &|| false).unwrap(),
        ElevationPoll::TimedOut
    );
    assert_eq!(
        poll_result(
            &dir.path().join("missing"),
            Duration::ZERO,
            Duration::ZERO,
            &|| true
        )
        .unwrap(),
        ElevationPoll::Cancelled
    );
    let empty = dir.path().join("empty.json");
    std::fs::File::create(&empty).unwrap();
    assert_eq!(
        poll_result(&empty, Duration::ZERO, Duration::ZERO, &|| false).unwrap(),
        ElevationPoll::TimedOut
    );
    let after = std::fs::metadata(&result).unwrap();
    assert_eq!(before.len(), after.len());
    assert_eq!(before.modified().unwrap(), after.modified().unwrap());
}

#[cfg(windows)]
#[test]
fn windows_runas_arguments_are_utf16_and_exactly_quoted() {
    use diskdrift_platform::elevation::windows_runas_command;

    let request = ElevationRequest {
        executable: PathBuf::from(r"C:\DiskDrift.exe"),
        store_path: PathBuf::from(r"C:\DiskDrift Store"),
        session_id: "0123456789abcdef0123456789abcdef".into(),
        session_path: PathBuf::from(r"C:\DiskDrift Store\helper\session.json"),
        result_path: PathBuf::from(r"C:\DiskDrift Store\helper\result.json"),
    };
    let expected: Vec<u16> = r#"--db "C:\DiskDrift Store" helper 0123456789abcdef0123456789abcdef"#
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();

    assert_eq!(windows_runas_command(&request), expected);
    assert_eq!(
        default_elevation_launcher().availability(),
        ElevationAvailability::PromptPerScan
    );
}
