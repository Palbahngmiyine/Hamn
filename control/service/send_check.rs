//! The TUI runs a command in `tokio::spawn`, and the resident process a service.
//! That compiles only while nothing that a command holds at an `await` is bound
//! to its thread, such as a `policy::Set`. Here it fails next to the change and
//! not in the TUI. Nothing calls this: it is enough that it compiles.
#![allow(dead_code)]
use super::*;
use crate::{model::Request, private_files::Lock};
use tokio_util::sync::CancellationToken;

fn spawns<T: Send>(_: T) {}

fn commands(e: &engine::Engines, o: &address::Openers, x: &wake::Context, r: &Request, c: &CancellationToken) {
    spawns(commands::dispatch(e, o, r, c, None));
    spawns(commands::start(x, o, c));
    spawns(commands::stop(x, o, c));
    spawns(commands::reset(x, o, c));
    spawns(commands::delete(x, o, true, c));
    spawns(commands::forget(x, o, c));
    spawns(view::status(x, o, None));
    spawns(view::list(&x.store, e, o));
}

fn a_registration(x: &wake::Context, o: &address::Openers, r: apply::Request, c: &CancellationToken) {
    spawns(apply::apply(x, o, r, c, None));
}

fn an_image(e: &engine::Engine, w: &wsl::Windows, i: &spec::Source, c: &CancellationToken) {
    spawns(image::choose(e, w, i, &[], &[], c, None));
    spawns(image::look(e, i));
}

#[allow(clippy::too_many_arguments)]
fn a_replacement(
    x: &wake::Context,
    o: &address::Openers,
    p: &probe::Site,
    d: policy::Definition,
    t: &admission::Settings,
    l: &Lock,
    u: tokio::time::Instant,
    c: &CancellationToken,
) {
    spawns(replace::replace(x, o, p, d, t, l, u, c));
}

fn on_and_off(x: &wake::Context, o: &address::Openers, t: &admission::Settings, c: &CancellationToken) {
    spawns(switch::bring_up(x, o, switch::Purpose::Start, t, c));
    spawns(switch::end(x, o, c));
}

fn a_run(
    x: wake::Context,
    l: &mut listener::Listener,
    m: &policy::MachineLimits,
    s: &tokio::sync::watch::Sender<driver::Status>,
    c: &CancellationToken,
) {
    spawns(driver::run(x, l, m, s, c));
}
