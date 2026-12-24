use super::*;
use crate::service::{
    spec,
    store::TestHome,
    wake::{self, bench::Bench},
};

fn with(label: &str, config: &str, check: impl FnOnce(ContainerCreateBody, Service<'_>)) {
    let home = TestHome::new(label);
    home.add("web", config);
    let service = home.store.service("web").unwrap();
    let spec = service.spec().unwrap().unwrap();
    let limits = Limits { memory: 128 << 20, memory_swap: 128 << 20, nano_cpus: Some(1_000_000_000) };
    check(body(service, &spec, &limits), service);
}

/// The engine may not start it by itself, keep its output, or publish a port.
#[test]
fn a_container_is_started_and_reached_by_hamn_alone() {
    with("o-plain", TestHome::CONFIG, |body, service| {
        let host = body.host_config.unwrap();
        assert_eq!(host.restart_policy.unwrap().name, Some(RestartPolicyNameEnum::NO));
        assert_eq!(host.log_config.unwrap().typ.as_deref(), Some("none"));
        assert!(host.port_bindings.is_none() && host.publish_all_ports.is_none() && host.binds.is_none());
        assert_eq!((host.memory, host.memory_swap), (Some(128 << 20), Some(128 << 20)));
        assert_eq!(host.network_mode, Some(service.names().name(&Object::Network)));
        // Those of the image.
        assert!(body.entrypoint.is_none() && body.cmd.is_none() && body.env.is_none());
        assert!(host.extra_hosts.is_none() && body.networking_config.is_none());
        let labels = body.labels.unwrap().into_iter().collect();
        let name =
            service.names().name(&Object::Service(spec::spec(&service.definition().unwrap().unwrap()).unwrap().number));
        assert!(service.store.home.owned(&name, &labels, false).is_some());
    });
}

#[test]
fn a_target_has_a_name_and_an_address_of_its_own() {
    let config = TestHome::CONFIG.replace("cpus: 1", "cpus: 1\nconnects: [db, cache-1]\ncommand: [run]\nargs: [a, b]");
    with("o-targets", &config, |body, service| {
        let host = body.host_config.unwrap();
        let addresses = link_local(2).unwrap();
        let hosts = [format!("db:{}", addresses.targets[0]), format!("cache-1:{}", addresses.targets[1])];
        assert_eq!(host.extra_hosts.unwrap(), hosts);
        let network = service.names().name(&Object::Network);
        let endpoints = body.networking_config.unwrap().endpoints_config.unwrap();
        let own = endpoints[&network].ipam_config.as_ref().unwrap().link_local_ips.clone().unwrap();
        assert_eq!(own, [addresses.service.to_string()]);
        assert_eq!(
            (body.entrypoint.unwrap(), body.cmd.unwrap()),
            (vec!["run".to_owned()], vec!["a".to_owned(), "b".into()])
        );
    });
}

#[ignore = "P5: needs the bodies of probe, address and the client of resident"]
#[tokio::test]
async fn a_container_that_is_gone_is_made_again() {
    let bench = Bench::new("o-again").await;
    bench.add("web", &bench.app, "idleSeconds: 60").await;
    let context = bench.context("web");
    let (service, site) = (context.service(), wake::site(&context).await.unwrap());
    let spec = service.spec().unwrap().unwrap();
    let first = ensure(&site, service, &spec).await.unwrap();
    assert!(service.holdings().unwrap().unwrap().root_disk_lost_ms.is_none());
    assert_eq!(ensure(&site, service, &spec).await.unwrap().id, first.id);
    site.engine.remove(&first.id).await.unwrap();
    let second = ensure(&site, service, &spec).await.unwrap();
    assert_ne!(second.id, first.id);
    let holdings = service.holdings().unwrap().unwrap();
    assert!(holdings.root_disk_lost_ms.is_some());
    assert_eq!(holdings.containers["7"].id, second.id);
}

/// The name decides nothing: it has no label of Hamn.
#[ignore = "P5: needs the bodies of probe, address and the client of resident"]
#[tokio::test]
async fn a_container_of_somebody_else_is_not_touched() {
    let bench = Bench::new("o-foreign").await;
    bench.add("web", &bench.app, "idleSeconds: 60").await;
    let context = bench.context("web");
    let (service, site) = (context.service(), wake::site(&context).await.unwrap());
    let spec = service.spec().unwrap().unwrap();
    let ours = ensure(&site, service, &spec).await.unwrap();
    site.engine.remove(&ours.id).await.unwrap();
    let body = ContainerCreateBody { image: Some(bench.app.clone()), ..ContainerCreateBody::default() };
    let (theirs, _) = site.engine.create(bare(&ours.name), body).await.unwrap();
    site.engine.start(&theirs).await.unwrap();
    assert_eq!(ensure(&site, service, &spec).await.err().unwrap().code, "invalidResponse");
    let within = Duration::from_secs(5);
    let quiet = quiet(&site.engine, service, &[spec.number], Probes::Remove, GRACE, within).await;
    assert!(matches!(quiet, Err(Fault::Broken(_))));
    remove_all(&site.engine, service, true).await.unwrap();
    assert!(site.engine.container(&theirs).await.unwrap().unwrap().running);
}
