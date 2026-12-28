//! The addresses of a service's own network (design.md 17.4).
//!
//! Docker's default ranges are enough for about 30 networks and belong to the
//! user, so Hamn names a range of 16 addresses for each service. Docker only
//! refuses a range that one of its own networks has: over a network of the
//! host it creates the bridge and takes that network's traffic. So the choice
//! is made here, from what the host's routes and interfaces say.
#![cfg_attr(not(test), allow(dead_code, reason = "tasks 15 and 16 use it"))]
use std::{fmt, net::Ipv4Addr};

/// The addresses of a service network: the gateway, the service, the outer
/// helper, and room.
const SERVICE_PREFIX: u8 = 28;
const SERVICE_SIZE: u64 = 16;

/// An IPv4 range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Subnet {
    base: u32,
    prefix: u8,
}

impl Subnet {
    /// The range that holds `address`, whose bits after `prefix` may be set, as
    /// in the address of an interface. `None` for a prefix over 32.
    pub fn new(address: Ipv4Addr, prefix: u8) -> Option<Self> {
        let mask = match prefix {
            0 => 0,
            1..=32 => u32::MAX << (32 - prefix),
            _ => return None,
        };
        Some(Self { base: address.to_bits() & mask, prefix })
    }

    /// Reads `192.168.1.5/24`, as the engine and the kernel's tools write it.
    /// `None` for anything else, IPv6 included. `ip route` leaves the prefix
    /// of a single address away: add `/32` before.
    pub fn parse(text: &str) -> Option<Self> {
        let (address, prefix) = text.split_once('/')?;
        if prefix.is_empty() || prefix.len() > 2 || !prefix.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        Self::new(address.parse().ok()?, prefix.parse().ok()?)
    }

    /// Where RootlessKit and its drivers stand in the network that they give to an
    /// engine: its second address. `None` for a range too small or too wide to be one.
    pub fn second(self) -> Option<Ipv4Addr> {
        (LEAST_PREFIX..=30).contains(&self.prefix).then(|| Ipv4Addr::from_bits(self.base + 2))
    }

    fn start(self) -> u64 {
        self.base.into()
    }

    /// The first address after the range.
    fn end(self) -> u64 {
        self.start() + (1 << (32 - self.prefix))
    }

    fn overlaps(self, other: Self) -> bool {
        self.start() < other.end() && other.start() < self.end()
    }
}

impl fmt::Display for Subnet {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}/{}", Ipv4Addr::from_bits(self.base), self.prefix)
    }
}

/// The ranges for private use (RFC 1918). A VPN often takes one of them as a
/// whole.
const PRIVATE: [Subnet; 3] = [
    Subnet { base: 0x0a00_0000, prefix: 8 },
    Subnet { base: 0xac10_0000, prefix: 12 },
    Subnet { base: 0xc0a8_0000, prefix: 16 },
];

/// Where a range is looked for first. Docker cuts the networks of the user from
/// 172.17.0.0 to 172.31.255.255 and from 192.168.0.0/16, and one service in
/// such a network takes all of it from the user. Nothing of that is here.
const NOT_OF_DOCKER: [Subnet; 2] = [PRIVATE[0], Subnet { base: PRIVATE[1].base, prefix: 16 }];
/// Where it is looked for when those are full: better than no service.
const OF_DOCKER: [Subnet; 2] = [PRIVATE[2], PRIVATE[1]];

/// A shorter prefix names no private network but "everything else": the
/// default route, or the two halves of it that a VPN puts before the default
/// route.
const LEAST_PREFIX: u8 = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoRange {
    /// The host's routes or addresses could not be read. Creating a network
    /// blindly can cut the host off from its own.
    Unknown,
    /// Every private range is taken.
    Full,
}

impl fmt::Display for NoRange {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self {
            Self::Unknown => "cannot read the networks of this computer, so no address range is safe to use",
            Self::Full => "every private address range is in use on this computer",
        })
    }
}

/// A free range for the network of a service.
///
/// `taken` holds every IPv4 route in every routing table and every interface
/// address of the computer whose kernel runs the engine, read just before, and
/// the ranges of the engine's networks; `None` when a part of that could not be
/// read. `seed` spreads the services, for example a hash of home and name.
/// When the engine still answers that the range overlaps, ask again with that
/// range added to `taken` and the next `attempt`, a few times: it looks
/// somewhere else, by turns first in 10.0.0.0/8 and in 172.16.0.0/16. No
/// attempt takes a default range of Docker while one of these two has room.
pub fn service_range(taken: Option<&[Subnet]>, seed: u64, attempt: u32) -> Result<Subnet, NoRange> {
    let taken: Vec<_> =
        taken.ok_or(NoRange::Unknown)?.iter().filter(|subnet| subnet.prefix >= LEAST_PREFIX).collect();
    // The first free range from `from` on that starts before `end`.
    let first_free = |from: u64, end: u64| {
        let mut start = from;
        while start < end {
            let range = Subnet { base: start as u32, prefix: SERVICE_PREFIX };
            match taken.iter().filter(|subnet| subnet.overlaps(range)).map(|subnet| subnet.end()).max() {
                None => return Some(range),
                Some(after) => start = after.next_multiple_of(SERVICE_SIZE),
            }
        }
        None
    };
    let place = mix(seed.wrapping_add(attempt.into()));
    let first = NOT_OF_DOCKER[attempt as usize % NOT_OF_DOCKER.len()];
    for block in std::iter::once(first).chain(NOT_OF_DOCKER).chain(OF_DOCKER) {
        let ranges = (block.end() - block.start()) / SERVICE_SIZE;
        let middle = block.start() + place % ranges * SERVICE_SIZE;
        if let Some(range) = first_free(middle, block.end()).or_else(|| first_free(block.start(), middle)) {
            return Ok(range);
        }
    }
    Err(NoRange::Full)
}

/// splitmix64's last step: neighbouring numbers end far apart.
fn mix(value: u64) -> u64 {
    let value = value.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    let value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    value ^ (value >> 31)
}

/// The most services that one can connect to (`connects` in the C parser).
pub const TARGETS_MAX: usize = 32;

/// The link-local addresses in the network of a service with `connects`: its
/// own, without which it has no route to the others, and one of the outer
/// helper for each target. They are written into the container as it is
/// created, so record them with its number and use the record from then on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkLocal {
    pub service: Ipv4Addr,
    /// In the order of `connects`.
    pub targets: Vec<Ipv4Addr>,
}

/// `None` for more than [`TARGETS_MAX`] targets. The range is far from the
/// addresses that clouds use (169.254.169.254 and its neighbours) and from the
/// first and last 256, which RFC 3927 reserves.
pub fn link_local(targets: usize) -> Option<LinkLocal> {
    let address = |last: usize| Ipv4Addr::new(169, 254, 100, last as u8);
    (targets <= TARGETS_MAX).then(|| LinkLocal {
        service: address(1),
        targets: (0..targets).map(|index| address(2 + index)).collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::{super::random::Random, *};

    fn subnets(texts: &[&str]) -> Vec<Subnet> {
        texts.iter().map(|text| Subnet::parse(text).unwrap_or_else(|| panic!("{text}"))).collect()
    }

    fn range(taken: &[&str], seed: u64, attempt: u32) -> Result<Subnet, NoRange> {
        service_range(Some(&subnets(taken)), seed, attempt)
    }

    #[test]
    fn reads_ranges_and_the_addresses_of_interfaces() {
        for (text, shown) in [
            ("172.17.0.0/16", "172.17.0.0/16"),
            ("192.168.1.5/24", "192.168.1.0/24"),
            ("10.1.2.3/32", "10.1.2.3/32"),
            ("255.255.255.255/1", "128.0.0.0/1"),
            ("10.0.0.0/0", "0.0.0.0/0"),
        ] {
            assert_eq!(Subnet::parse(text).unwrap().to_string(), shown);
        }
        for bad in ["", "/", "10.0.0.0", "10.0.0.0/", "10.0.0.0/33", "10.0.0.0/+8", "10.0.0.0/008", "10.0.0/8",
            "fd00::/8", "10.0.0.0/8/8", " 10.0.0.0/8", "10.0.0.256/8"] {
            assert_eq!(Subnet::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn overlap_is_judged_on_both_edges() {
        let overlap = |a: &str, b: &str| {
            let (a, b) = (Subnet::parse(a).unwrap(), Subnet::parse(b).unwrap());
            assert_eq!(a.overlaps(b), b.overlaps(a));
            a.overlaps(b)
        };
        assert!(overlap("10.0.0.16/28", "10.0.0.0/8"));
        assert!(overlap("10.0.0.16/28", "10.0.0.31/32"));
        assert!(!overlap("10.0.0.16/28", "10.0.0.32/32"));
        assert!(!overlap("10.0.0.16/28", "10.0.0.15/32"));
        assert!(overlap("255.255.255.240/28", "0.0.0.0/0"));
    }

    #[test]
    fn without_the_routes_there_is_no_range() {
        assert_eq!(service_range(None, 1, 0), Err(NoRange::Unknown));
        assert!(service_range(Some(&[]), 1, 0).is_ok());
    }

    #[test]
    fn goes_around_what_is_taken_and_through_every_private_range() {
        let inside = |range: Subnet, block: &str| range.overlaps(Subnet::parse(block).unwrap());
        for seed in 0..200 {
            assert!(inside(range(&[], seed, 0).unwrap(), "10.0.0.0/8"));
            // A VPN that takes all of 10.0.0.0/8.
            assert!(inside(range(&["10.0.0.0/8"], seed, 0).unwrap(), "172.16.0.0/12"));
            assert!(inside(range(&["10.0.0.0/8", "172.16.0.0/12"], seed, 0).unwrap(), "192.168.0.0/16"));
            // One free range is left, wherever the search starts.
            let full = ["10.0.0.0/8", "172.16.0.0/12", "192.168.128.0/17", "192.168.0.0/18", "192.168.96.0/19",
                "192.168.64.0/20", "192.168.80.0/21", "192.168.88.0/22", "192.168.92.0/23", "192.168.94.0/24",
                "192.168.95.128/25", "192.168.95.0/26", "192.168.95.96/27", "192.168.95.64/28"];
            assert_eq!(range(&full, seed, 0).unwrap().to_string(), "192.168.95.80/28");
            let mut last = subnets(&full);
            last.push(Subnet::parse("192.168.95.95/32").unwrap());
            assert_eq!(service_range(Some(&last), seed, 0), Err(NoRange::Full));
        }
    }

    /// Docker divides 172.17.0.0 to 172.31.255.255 into 15 networks and
    /// 192.168.0.0/16 into 16 for the user (libnetwork/ipamutils), and a
    /// service in one of them takes it as a whole.
    #[test]
    fn the_ranges_of_docker_are_the_last_ones_to_be_used() {
        let docker = subnets(&["172.17.0.0/16", "172.18.0.0/15", "172.20.0.0/14", "172.24.0.0/13", "192.168.0.0/16"]);
        let of_docker = |range: Subnet| docker.iter().any(|subnet| subnet.overlaps(range));
        for seed in 0..200 {
            // The first one, and the next ones after the engine saw an overlap.
            for attempt in 0..6 {
                assert!(!of_docker(range(&[], seed, attempt).unwrap()), "{seed} {attempt}");
                // A VPN that takes all of 10.0.0.0/8, or a cloud 172.16.0.0/16.
                assert!(!of_docker(range(&["10.0.0.0/8"], seed, attempt).unwrap()), "{seed} {attempt}");
                assert!(!of_docker(range(&["172.16.0.0/16"], seed, attempt).unwrap()), "{seed} {attempt}");
                // Better than no service.
                assert!(of_docker(range(&["10.0.0.0/8", "172.16.0.0/16"], seed, attempt).unwrap()));
                assert!(of_docker(range(&["10.0.0.0/8", "172.16.0.0/16", "192.168.0.0/16"], seed, attempt).unwrap()));
            }
        }
    }

    #[test]
    fn a_default_route_takes_nothing() {
        let free = range(&[], 7, 0);
        assert_eq!(range(&["0.0.0.0/0"], 7, 0), free);
        assert_eq!(range(&["0.0.0.0/1", "128.0.0.0/1"], 7, 0), free);
        // A prefix of 8 is a network.
        assert_ne!(range(&["10.0.0.0/8"], 7, 0), free);
    }

    #[test]
    fn a_next_attempt_looks_elsewhere() {
        // The engine refuses for a reason that is not in `taken`.
        let ranges: Vec<_> = (0..4).map(|attempt| range(&[], 7, attempt).unwrap().to_string()).collect();
        for (range, block) in ranges.iter().zip(["10.", "172.16.", "10.", "172.16."]) {
            assert!(range.starts_with(block), "{ranges:?}");
        }
        assert!(ranges[0] != ranges[2] && ranges[1] != ranges[3], "{ranges:?}");
        assert_eq!(range(&[], 7, 0), range(&[], 7, 0));
        assert!(range(&[], u64::MAX, u32::MAX).is_ok());
    }

    #[test]
    fn a_range_is_private_aligned_and_free_whatever_is_taken() {
        let mut random = Random(20261223);
        let mut found = 0;
        for _ in 0..5_000 {
            let taken: Vec<_> = (0..random.below(40))
                .map(|_| {
                    let block = random.pick(&PRIVATE).base;
                    let address = Ipv4Addr::from_bits(block | (random.next() as u32 & 0x000f_ffff));
                    Subnet::new(address, random.below(33) as u8).unwrap()
                })
                .collect();
            let Ok(range) = service_range(Some(&taken), random.next(), random.below(5) as u32) else {
                continue;
            };
            assert_eq!((range.prefix, range.base % 16), (28, 0));
            assert!(PRIVATE.iter().any(|block| block.start() <= range.start() && range.end() <= block.end()));
            assert!(taken.iter().all(|subnet| subnet.prefix < 8 || !subnet.overlaps(range)), "{range} in {taken:?}");
            found += 1;
        }
        assert!(found > 4_000, "{found}");
    }

    /// Two services with one range would meet at the engine. 5,000 random
    /// places among the 2^20 of 10.0.0.0/8 give about 12 such pairs.
    #[test]
    fn neighbouring_seeds_are_spread() {
        let services: std::collections::HashSet<_> =
            (0..5_000).map(|seed| range(&[], seed, 0).unwrap().to_string()).collect();
        assert!(services.len() > 4_950, "{}", services.len());
    }

    #[test]
    fn link_local_addresses_differ_and_are_none_of_a_cloud() {
        assert_eq!(link_local(33), None);
        assert_eq!(link_local(0).unwrap().targets.len(), 0);
        let LinkLocal { service, targets } = link_local(32).unwrap();
        assert_eq!(targets.len(), 32);
        let mut all = targets.clone();
        all.push(service);
        for address in &all {
            let [a, b, c, last] = address.octets();
            assert!((a, b) == (169, 254) && c != 0 && c != 255 && c != 169 && c != 170 && last != 0 && last != 255);
            assert!(address.is_link_local());
        }
        all.sort();
        all.dedup();
        assert_eq!(all.len(), 33);
        // The first targets keep their addresses when more are added.
        assert_eq!(link_local(3).unwrap().targets, targets[..3]);
    }
}
