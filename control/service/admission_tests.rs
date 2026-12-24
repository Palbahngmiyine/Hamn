use super::*;
use crate::service::{store::TestHome, wake::bench::Bench};

fn texts(name: &str, text: &str) -> BTreeMap<String, String> {
    BTreeMap::from([(name.to_owned(), text.to_owned())])
}

/// A limit that nothing measures would never refuse (13.19).
#[test]
fn a_setting_that_the_system_cannot_measure_is_refused() {
    let code = |name, text, system| parse(texts(name, text), system).err().map(|failure| failure.code);
    let invalid = Some("invalidRequest".to_owned());
    for system in [System::Linux, System::Windows] {
        assert_eq!(code(NAMES[0], "1024", system), None);
        assert_eq!(code(NAMES[0], "much", system), invalid);
        for (name, text) in [(NAMES[1], "warn"), (NAMES[2], "2"), (NAMES[3], "20")] {
            let asked = parse(texts(name, text), system).err().unwrap();
            assert_eq!(asked.code, "invalidRequest");
            assert!(asked.message.contains(name), "{}", asked.message);
        }
        assert_eq!(code(NAMES[1], "critical", system), None);
    }
}

#[test]
fn a_service_without_a_record_has_the_defaults() {
    let home = TestHome::new("m-default");
    home.add("web", TestHome::CONFIG);
    let service = home.store.service("web").unwrap();
    assert!(recorded(service).unwrap().texts.is_empty());
    let given = texts(NAMES[0], "1024");
    service.write(Record::Admission, &given).unwrap();
    let settings = recorded(service).unwrap();
    assert_eq!((settings.texts, settings.limits.memory_reserve_mib()), (given, 1024));
}

const NOTHING: Measured =
    Measured { total_mib: None, running_mib: None, pressure: None, left_mib: None, windows_left_mib: None };

fn judged(label: &str, measured: Measured) -> std::result::Result<(), Value> {
    let home = TestHome::new(label);
    home.add("web", TestHome::CONFIG);
    let spec = home.store.service("web").unwrap().spec().unwrap().unwrap();
    let limits = parse(texts(NAMES[0], "1024"), System::Linux).unwrap().limits;
    let running = [Row { name: "db".into(), memory_mib: 1000, verified: true }];
    decide("web", &spec, &limits, &measured, &running)
}

/// The members of `refusal_json` in host/core/admission.c, which the TUI reads.
#[test]
fn a_refusal_has_the_members_of_macos() {
    let fits = Measured {
        pressure: Some(accounting::Pressure::Normal),
        total_mib: Some(2152),
        running_mib: Some(1000),
        ..NOTHING
    };
    assert!(judged("m-fits", fits).is_ok());
    let full = Measured {
        pressure: Some(accounting::Pressure::Normal),
        total_mib: Some(2151),
        running_mib: Some(1000),
        ..NOTHING
    };
    let refusal = judged("m-full", full).unwrap_err();
    assert_eq!(
        refusal,
        json!({
            "admission": "refused",
            "profile": "web",
            "request": {"cpus": 1, "memoryMiB": 128},
            "reasons": ["memory"],
            "unread": ["loadAverage1m", "logicalCpus", "powerSource", "batteryPercent"],
            "measured": {
                "memoryPressure": "normal", "totalMemoryMiB": 2151, "runningMemoryMiB": 1000,
                "loadAverage1m": null, "logicalCpus": null, "powerSource": null, "batteryPercent": null,
            },
            "limits": {
                "memoryReserveMiB": 1024, "memoryPressure": "critical", "maxLoadPerCpu": null, "minBatteryPercent": 0,
            },
            "runningProfiles": [{"name": "db", "memoryMiB": 1000, "verified": true}],
        })
    );
    let sentence = sentence(&refusal);
    for part in ["1000 MiB", "128 MiB", "2151 MiB", "1024 MiB", "HAMN_ADMISSION_MEMORY_RESERVE_MIB", "db"] {
        assert!(sentence.contains(part), "{part} in {sentence}");
    }
}

#[test]
fn what_cannot_be_measured_refuses() {
    let refusal = judged("m-nothing", NOTHING).unwrap_err();
    assert_eq!(refusal["reasons"], json!(["measurementFailed"]));
    assert_eq!(refusal["unread"].as_array().unwrap().len(), 7);
    assert_eq!(sentence(&refusal), "its memory cannot be measured; running services: db");
}

#[tokio::test]
async fn a_service_that_does_not_fit_beside_another_is_refused() {
    let (bench, _web) = Bench::on("m-beside").await;
    let context = bench.context("db");
    bench.add("db", &bench.app, "idleSeconds: 60").await;
    let service = context.service();
    let spec = service.spec().unwrap().unwrap();
    for (total, fits) in [(256_u64, true), (255, false)] {
        bench.engine.info("MemTotal", (total << 20).into());
        let site = crate::service::wake::site(&context).await.unwrap();
        match promise(&context.engines, service, &site, &spec).await.unwrap() {
            Ok(promise) => {
                assert!(fits && bench.promised("db"));
                drop(promise);
            }
            Err(refusal) => {
                assert!(!fits);
                assert_eq!(refusal["runningProfiles"], json!([{"name": "web", "memoryMiB": 128, "verified": true}]));
            }
        }
        // A promise that nobody kept goes with it.
        assert!(!bench.promised("db"));
    }

    // What this engine says of its own counts, and no record of one.
    let web = bench.store.service("web").unwrap();
    let recorded = web.read::<On>(Record::On).unwrap().unwrap();
    std::fs::write(web.dir().join("service-on.json"), "{").unwrap();
    let site = crate::service::wake::site(&context).await.unwrap();
    let refusal = promise(&context.engines, service, &site, &spec).await.unwrap().err().unwrap();
    assert_eq!(refusal["runningProfiles"], json!([{"name": "web", "memoryMiB": 128, "verified": true}]));
    web.write(Record::On, &recorded).unwrap();

    // One on in another engine counts, also when the record of its holdings
    // cannot be read.
    bench.add("far", &bench.app, "idleSeconds: 60").await;
    bench.engine.info("MemTotal", (256_u64 << 20).into());
    let site = crate::service::wake::site(&context).await.unwrap();
    let far = bench.store.service("far").unwrap();
    let on = On {
        schema_version: 1,
        place: far.holdings().unwrap().unwrap().place,
        engine_id: "another".into(),
        memory_mib: 128,
        boot_id: site.kernel.boot_id.clone(),
        host_boot: boot().unwrap(),
    };
    far.write(Record::On, &on).unwrap();
    far.update_holdings(|holdings| holdings.engine_id = "another".into()).unwrap();
    for damaged in [false, true] {
        if damaged {
            std::fs::write(far.dir().join("service-engine.json"), "{").unwrap();
            assert!(far.recorded().is_err());
        }
        let refusal = promise(&context.engines, service, &site, &spec).await.unwrap().err().unwrap();
        assert_eq!(
            refusal["runningProfiles"],
            json!([
                {"name": "far", "memoryMiB": 128, "verified": false},
                {"name": "web", "memoryMiB": 128, "verified": true},
            ])
        );
    }
    // Nobody else can tell whether it is on.
    std::fs::write(far.dir().join("service-on.json"), "{").unwrap();
    let failure = promise(&context.engines, service, &site, &spec).await.err().unwrap();
    assert!(failure.message.contains("vm stop --profile far"), "{}", failure.message);
}
