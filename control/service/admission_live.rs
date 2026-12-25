//! Two real engines on the kernel that this test runs on, one of which goes
//! away. `HAMN_ENGINE_TEST_SOCKET` and `HAMN_ENGINE_TEST_SECOND` are their
//! sockets; the file of the second is moved and moved back.
//! `HAMN_ENGINE_TEST_IMAGE` is an image in both with `/bin/sh` and `sleep`.
//! Nothing is pulled, and what is made is removed again, also after a failure.
use super::*;
use crate::service::{
    policy::identity::Object,
    store::{Made, TestHome},
};
use bollard::models::{ContainerCreateBody, HostConfig};
use std::{path::PathBuf, sync::Arc};

const MIB: u64 = 1 << 20;

struct Live {
    home: TestHome,
    image: String,
}
impl Live {
    fn service<'a>(&'a self, name: &'a str) -> Service<'a> {
        self.home.store.service(name).unwrap()
    }
    /// Registers it and starts a container with its name, labels and limit, as
    /// `vm start` would. `sleep` uses next to nothing of the limit.
    async fn runs(&self, place: &Place, name: &str, memory_mib: u64) {
        self.home.add(name, &config(memory_mib));
        let (service, engine) = (self.service(name), Engines::default().engine(place).unwrap());
        let number = service.spec().unwrap().unwrap().number;
        let object = Object::Service(number.clone());
        let labels = service.names().labels(&object).into_iter().map(|(key, value)| (key.to_owned(), value));
        let body = ContainerCreateBody {
            image: Some(self.image.clone()),
            entrypoint: Some(vec!["/bin/sh".into(), "-c".into()]),
            cmd: Some(vec!["exec sleep 300".into()]),
            labels: Some(labels.collect()),
            host_config: Some(HostConfig {
                memory: Some((memory_mib * MIB) as i64),
                memory_swap: Some((memory_mib * MIB) as i64),
                network_mode: Some("none".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let (id, _) = engine.create(&service.names().name(&object), body).await.unwrap();
        let described = engine.describe().await.unwrap();
        let made = Made { id: id.clone(), anonymous_volumes: Vec::new() };
        service
            .update_holdings(|holdings| {
                (holdings.place, holdings.engine_id) = (place.clone(), described.id.clone());
                holdings.shared_kernel = Some(clock::boot().unwrap());
                holdings.containers.insert(number.to_string(), made);
            })
            .unwrap();
        engine.start(&id).await.unwrap();
        let on = On {
            schema_version: 1,
            place: place.clone(),
            engine_id: described.id,
            memory_mib: memory_mib as u32,
            boot_id: clock::boot().unwrap(),
            host_boot: clock::boot().unwrap(),
        };
        service.write(Record::On, &on).unwrap();
    }
    /// Whether `db` with this limit may start in the engine of `site`.
    async fn asks(&self, site: &Site, memory_mib: u64) -> std::result::Result<(), Value> {
        let service = self.service("db");
        service.set_config(&config(memory_mib)).unwrap();
        let spec = service.spec().unwrap().unwrap();
        promise(&Engines::default(), service, site, &spec).await.unwrap().map(drop)
    }
}
fn config(memory_mib: u64) -> String {
    TestHome::CONFIG.replace("memoryMiB: 128", &format!("memoryMiB: {memory_mib}"))
}
fn rows(refusal: &Value) -> Vec<(&str, &Value, bool)> {
    let rows = refusal["runningProfiles"].as_array().unwrap().iter();
    rows.map(|row| (row["name"].as_str().unwrap(), &row["memoryMiB"], row["verified"].as_bool().unwrap())).collect()
}

#[tokio::test]
#[ignore = "run with two Docker Engines by hand: it makes containers in them, removes them again and moves a socket"]
async fn admission() {
    let variable = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"));
    let [first, second] =
        ["HAMN_ENGINE_TEST_SOCKET", "HAMN_ENGINE_TEST_SECOND"].map(|name| PathBuf::from(variable(name)));
    let away = second.with_extension("away");
    let places = [&first, &second].map(|path| Place::Unix(path.to_str().unwrap().to_owned()));
    let live = Arc::new(Live { home: TestHome::new("a-live"), image: variable("HAMN_ENGINE_TEST_IMAGE") });
    // Joined, so that it has ended before anything is removed.
    let result = tokio::spawn(two_engines(live.clone(), places.clone(), second.clone(), away.clone())).await;
    if away.exists() {
        std::fs::rename(&away, &second).unwrap();
    }
    for place in &places {
        let engine = Engines::default().engine(place).unwrap();
        for container in engine.containers(&live.home.store.home.label()).await.unwrap() {
            engine.remove(&container.id).await.unwrap();
        }
    }
    result.unwrap();
}

async fn two_engines(live: Arc<Live>, places: [Place; 2], second: PathBuf, away: PathBuf) {
    let engine = Engines::default().engine(&places[0]).unwrap();
    let described = engine.describe().await.unwrap();
    let total = described.total_memory_bytes / MIB;
    live.runs(&places[0], "near", 128).await;
    live.runs(&places[1], "far", 128).await;
    live.home.add("db", &config(128));
    let (id, boot) = (described.id.clone(), clock::boot().unwrap());
    let holds = |holdings: &mut Holdings| {
        (holdings.place, holdings.engine_id, holdings.shared_kernel) = (places[0].clone(), id, Some(boot.clone()))
    };
    live.service("db").update_holdings(holds).unwrap();
    let kernel = probe::Kernel { boot_id: boot.clone(), here: true };
    let site = Site { engine, described, helper: String::new(), kernel };

    for silent in [false, true] {
        if silent {
            std::fs::rename(&second, &away).unwrap();
        }
        assert_eq!(live.asks(&site, 128).await, Ok(()), "silent: {silent}");
        // One MiB more than is left beside both.
        let refusal = live.asks(&site, total - 2 * 128 + 1).await.unwrap_err();
        println!("silent: {silent}: {}", sentence(&refusal));
        assert!(refusal["reasons"].as_array().unwrap().contains(&json!("memory")), "{refusal}");
        assert_eq!(rows(&refusal), [("far", &json!(128), !silent), ("near", &json!(128), true)]);
        assert_eq!(refusal["measured"]["runningMemoryMiB"], json!(256));

        // The definition of db is the one that does not fit.
        let begun = std::time::Instant::now();
        let names = ["db", "far", "near"].map(String::from);
        let seen = outlook(&Engines::default(), &live.home.store, &names).await.wakes;
        println!("outlook of {} in {:?}", seen.len(), begun.elapsed());
        assert_eq!(rows(seen["db"].as_ref().unwrap().as_ref().unwrap_err()), rows(&refusal));
        let admitted = |name: &str| seen.get(name).and_then(|told| told.as_ref().ok()).map(Verdict::is_ok);
        assert_eq!((admitted("near"), admitted("far")), (Some(true), (!silent).then_some(true)));
        assert!(live.service("db").read::<On>(Record::On).unwrap().is_none());
    }
}
