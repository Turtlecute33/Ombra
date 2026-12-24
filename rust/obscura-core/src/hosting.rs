//! The hosting rules (Ombra patch P53). Each entry relay and each exit is at a hosting company. The user can demand
//! different companies for the two hops, and can exclude companies from a hop. The rules fail closed: a server with an
//! unknown company does not fit a rule that touches its hop. The app has the same predicate, and
//! `kotlin_contract_test.rs` compares the two.

use crate::cached_value::CachedValue;
use crate::hosting_table::{COMPANIES, Company};
use obscuravpn_api::cmd::ExitList;
use obscuravpn_api::types::{OneExit, OneRelay};
use serde::{Deserialize, Serialize, Serializer};
use std::borrow::Cow;
use std::collections::BTreeSet;
use std::net::Ipv4Addr;
use std::sync::Arc;

/// Companies that only the tests know: the loopback relay of `test_relay.rs` is at `Test A`. No real server has these
/// host names (`xa` and `xb` are no country codes) or addresses.
#[cfg(test)]
const TEST_COMPANIES: &[Company] = &[
    Company { name: "Test A", exit_blocks: &["xa-tst-wg-0"], relay_prefixes: &[([127, 0, 0, 0], 8)] },
    Company { name: "Test B", exit_blocks: &["xb-tst-wg-0"], relay_prefixes: &[([198, 51, 100, 0], 24)] },
];
#[cfg(not(test))]
const TEST_COMPANIES: &[Company] = &[];

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HostingRules {
    /// The entry relay and the exit must be at different companies.
    pub different: bool,
    pub excluded_entry: BTreeSet<String>,
    pub excluded_exit: BTreeSet<String>,
}

impl HostingRules {
    pub fn is_active(&self) -> bool {
        self.different || !self.excluded_entry.is_empty() || !self.excluded_exit.is_empty()
    }

    /// Whether the rules allow an entry relay and an exit at these companies (`None`: not known).
    pub fn allows(&self, entry: Option<&str>, exit: Option<&str>) -> bool {
        let hop_ok =
            |company: Option<&str>, excluded: &BTreeSet<String>| excluded.is_empty() || company.is_some_and(|company| !excluded.contains(company));
        let different = matches!((entry, exit), (Some(entry), Some(exit)) if entry != exit);
        hop_ok(entry, &self.excluded_entry) && hop_ok(exit, &self.excluded_exit) && (!self.different || different)
    }
}

#[cfg(test)]
impl HostingRules {
    pub(crate) fn for_test(different: bool, excluded_entry: &[&str], excluded_exit: &[&str]) -> Self {
        let set = |names: &[&str]| names.iter().map(|name| name.to_string()).collect();
        Self { different, excluded_entry: set(excluded_entry), excluded_exit: set(excluded_exit) }
    }
}

fn companies() -> impl Iterator<Item = &'static Company> {
    COMPANIES.iter().chain(TEST_COMPANIES)
}

/// The company of an exit, from the Mullvad host name in its `provider_id` or, when that gives nothing, in its `id`.
pub fn of_exit(exit: &OneExit) -> Option<&'static str> {
    of_host_name(&exit.provider_id).or_else(|| of_host_name(&exit.id))
}

pub fn of_relay(relay: &OneRelay) -> Option<&'static str> {
    of_ip(relay.ip_v4)
}

pub fn of_ip(ip: Ipv4Addr) -> Option<&'static str> {
    companies()
        .find(|company| company.relay_prefixes.iter().any(|prefix| contains(*prefix, ip)))
        .map(|company| company.name)
}

fn of_host_name(host_name: &str) -> Option<&'static str> {
    let block = exit_block(host_name)?;
    companies()
        .find(|company| company.exit_blocks.contains(&block))
        .map(|company| company.name)
}

/// `us-nyc-wg-301` is in the block `us-nyc-wg-3`. `None` for a text that does not have exactly this form.
fn exit_block(host_name: &str) -> Option<&str> {
    let [c1, c2, b'-', c3, c4, c5, b'-', b'w', b'g', b'-', digits @ ..] = host_name.as_bytes() else {
        return None;
    };
    let has_form = [c1, c2, c3, c4, c5].iter().all(|c| c.is_ascii_lowercase()) && digits.len() == 3 && digits.iter().all(u8::is_ascii_digit);
    if has_form { host_name.get(..11) } else { None }
}

/// Never true for a length of 0 or above 32, which the table does not have.
fn contains((network, length): ([u8; 4], u8), ip: Ipv4Addr) -> bool {
    let mask = 32u32.checked_sub(length.into()).and_then(|host_bits| u32::MAX.checked_shl(host_bits));
    mask.is_some_and(|mask| u32::from(ip) & mask == u32::from_be_bytes(network))
}

/// The relays of `relays` that the rules allow with one or more of `exits`.
pub fn relays_with_exit(rules: &HostingRules, relays: Vec<OneRelay>, exits: &[&OneExit]) -> Vec<OneRelay> {
    let exit_companies: BTreeSet<Option<&str>> = exits.iter().map(|exit| of_exit(exit)).collect();
    let has_exit = |relay: &OneRelay| {
        let entry = of_relay(relay);
        exit_companies.iter().any(|exit| rules.allows(entry, *exit))
    };
    relays.into_iter().filter(has_exit).collect()
}

/// The exits of `exits` that the rules allow with `relay`. Without a rule, `exits` itself.
pub fn allowed_exits<'a>(rules: &HostingRules, relay: &OneRelay, exits: &'a [OneExit]) -> Cow<'a, [OneExit]> {
    if !rules.is_active() {
        return Cow::Borrowed(exits);
    }
    let entry = of_relay(relay);
    Cow::Owned(exits.iter().filter(|exit| rules.allows(entry, of_exit(exit))).cloned().collect())
}

/// A server as the API gives it, with the key `hosting` when its company is known.
#[derive(Serialize)]
struct Labelled<'a, T> {
    #[serde(flatten)]
    server: &'a T,
    #[serde(skip_serializing_if = "Option::is_none")]
    hosting: Option<&'static str>,
}

fn labelled_exit(exit: &OneExit) -> Labelled<'_, OneExit> {
    Labelled { server: exit, hosting: of_exit(exit) }
}

fn labelled_relay(relay: &OneRelay) -> Labelled<'_, OneRelay> {
    Labelled { server: relay, hosting: of_relay(relay) }
}

/// `ExitList` with labelled exits.
#[derive(Serialize)]
struct LabelledExitList<'a> {
    exits: Vec<Labelled<'a, OneExit>>,
}

// For `serialize_with`, so that the upstream types stay as they are.

pub(crate) fn serialize_exit<S: Serializer>(exit: &OneExit, serializer: S) -> Result<S::Ok, S::Error> {
    labelled_exit(exit).serialize(serializer)
}

pub(crate) fn serialize_relay<S: Serializer>(relay: &OneRelay, serializer: S) -> Result<S::Ok, S::Error> {
    labelled_relay(relay).serialize(serializer)
}

pub(crate) fn serialize_exit_list<S: Serializer>(list: &CachedValue<Arc<ExitList>>, serializer: S) -> Result<S::Ok, S::Error> {
    let exits = list.value.exits.iter().map(labelled_exit).collect();
    with_value(list, LabelledExitList { exits }).serialize(serializer)
}

pub(crate) fn serialize_relay_list<S: Serializer>(list: &CachedValue<Arc<Vec<OneRelay>>>, serializer: S) -> Result<S::Ok, S::Error> {
    let relays: Vec<_> = list.value.iter().map(labelled_relay).collect();
    with_value(list, relays).serialize(serializer)
}

fn with_value<T, V>(list: &CachedValue<T>, value: V) -> CachedValue<V> {
    CachedValue { version: list.version.clone(), last_updated: list.last_updated, value }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_relay::exit_with_provider_id as exit;
    use obscuravpn_api::types::{CityCode, CountryCode, RelayPreferredExit};
    use serde_json::{Value, json};
    use std::time::{Duration, SystemTime};

    const A: Option<&str> = Some("Test A");
    const B: Option<&str> = Some("Test B");

    fn relay(ip_v4: &str) -> OneRelay {
        OneRelay {
            id: ip_v4.into(),
            city_code: CityCode { country_code: CountryCode("DE".into()), city_code: "fra".into() },
            city_name: "Frankfurt".into(),
            preferred_exits: vec![RelayPreferredExit { id: "FRA-001".into() }],
            ip_v4: ip_v4.parse().unwrap(),
            ports: vec![443, 8443],
            tls_cert: vec![0x30, 0x82, 0x01, 0xb3],
        }
    }

    #[test]
    fn each_rule_alone_and_combined() {
        let servers = [A, B, None];
        let allowed = |rules: &HostingRules| {
            let pairs = servers.iter().flat_map(|entry| servers.iter().map(move |exit| (*entry, *exit)));
            pairs.filter(|(entry, exit)| rules.allows(*entry, *exit)).collect::<Vec<_>>()
        };

        let none = HostingRules::for_test(false, &[], &[]);
        assert!(!none.is_active());
        assert_eq!(allowed(&none).len(), 9, "no rule allows everything, also unknown companies");

        let different = HostingRules::for_test(true, &[], &[]);
        assert_eq!(allowed(&different), [(A, B), (B, A)]);
        // An unknown company fails only on the hop that a rule touches.
        let no_entry_a = HostingRules::for_test(false, &["Test A"], &[]);
        assert_eq!(allowed(&no_entry_a), [(B, A), (B, B), (B, None)]);
        let no_exit_a = HostingRules::for_test(false, &[], &["Test A"]);
        assert_eq!(allowed(&no_exit_a), [(A, B), (B, B), (None, B)]);

        assert_eq!(allowed(&HostingRules::for_test(true, &["Test A"], &[])), [(B, A)]);
        assert_eq!(allowed(&HostingRules::for_test(true, &[], &["Test A"])), [(A, B)]);
        assert_eq!(allowed(&HostingRules::for_test(false, &["Test A"], &["Test A"])), [(B, B)]);
        assert_eq!(allowed(&HostingRules::for_test(true, &["Test A"], &["Test A"])), []);
        for rules in [different, no_entry_a, no_exit_a] {
            assert!(rules.is_active());
        }
    }

    #[test]
    fn the_company_of_an_exit() {
        assert_eq!(of_exit(&exit("NYC-001", "xa-tst-wg-001")), A);
        assert_eq!(of_exit(&exit("xb-tst-wg-099", "NYC-001")), B, "the id is the host name");
        assert_eq!(of_exit(&exit("xb-tst-wg-001", "xa-tst-wg-001")), A, "provider_id comes first");
        assert_eq!(of_exit(&exit("xa-tst-wg-101", "xb-tst-wg-201")), None, "another block");
        for text in [
            "",
            "x",
            "-",
            "xa-tst-wg-00",
            "xa-tst-wg-0011",
            "XA-tst-wg-001",
            "xa-TST-wg-001",
            "xa-tst-WG-001",
            "xa_tst-wg-001",
            "xa-tst-wg-00a",
            "xa-tst-wg-0 1",
            " xa-tst-wg-001",
            "xa-tst-wg-001\n",
            "xa-tst-wg-00\u{e9}",
            "xa-tst-wg-\u{661}\u{662}",
            "\u{e9}-tst-wg-001",
            "xa-ts\u{e9}wg-001",
            "\u{1f980}\u{1f980}\u{1f980}\u{1f980}",
            "us-nyc-wg-30",
            "us-nyc-wg-3011",
        ] {
            assert_eq!(of_exit(&exit(text, text)), None, "{text:?}");
        }
    }

    #[test]
    fn the_company_of_an_address() {
        let of = |ip: &str| of_ip(ip.parse().unwrap());
        assert_eq!(of("198.51.100.0"), B);
        assert_eq!(of("198.51.100.255"), B);
        assert_eq!(of("198.51.99.255"), None);
        assert_eq!(of("198.51.101.0"), None);
        assert_eq!(of("127.0.0.1"), A);
        assert_eq!(of_relay(&relay("127.0.0.1")), A);
        assert_eq!(of("0.0.0.0"), None);
        assert_eq!(of("255.255.255.255"), None);

        let ip: Ipv4Addr = "192.0.2.1".parse().unwrap();
        assert!(contains(([192, 0, 2, 1], 32), ip));
        assert!(!contains(([192, 0, 2, 0], 32), ip));
        // Lengths that are not in the table: no match and no panic.
        for length in [0, 33, u8::MAX] {
            assert!(!contains(([0, 0, 0, 0], length), ip), "{length}");
        }
    }

    #[test]
    fn the_shipped_table_is_consistent() {
        let names: BTreeSet<&str> = COMPANIES.iter().map(|company| company.name).collect();
        assert_eq!(names.len(), COMPANIES.len(), "a company has more than one entry");
        assert!(TEST_COMPANIES.iter().all(|company| !names.contains(company.name)));

        let blocks: Vec<&str> = COMPANIES.iter().flat_map(|company| company.exit_blocks).copied().collect();
        assert_eq!(blocks.iter().collect::<BTreeSet<_>>().len(), blocks.len(), "a block has two companies");
        for block in blocks {
            assert_eq!(exit_block(&format!("{block}01")), Some(block));
        }

        // First and last address of each prefix. In order of the addresses, no two prefixes overlap.
        let mut ranges = Vec::new();
        for (network, length) in COMPANIES.iter().flat_map(|company| company.relay_prefixes).copied() {
            assert!((8..=32).contains(&length), "{network:?}/{length}");
            let first = u32::from_be_bytes(network);
            let host_mask = u32::MAX.checked_shr(length.into()).unwrap_or(0);
            assert_eq!(first & host_mask, 0, "{network:?}/{length} has host bits");
            ranges.push((first, first | host_mask));
        }
        ranges.sort_unstable();
        for pair in ranges.windows(2) {
            assert!(pair[0].1 < pair[1].0, "two prefixes overlap: {pair:?}");
        }

        // The company that has relays and exits: the two lists must use one name for it.
        let data_packet = COMPANIES.iter().find(|company| company.name == "DataPacket").unwrap();
        assert!(!data_packet.exit_blocks.is_empty() && !data_packet.relay_prefixes.is_empty());
        let (network, length) = data_packet.relay_prefixes[0];
        let last = u32::from_be_bytes(network) | u32::MAX.checked_shr(length.into()).unwrap_or(0);
        assert_eq!(of_ip(network.into()), Some("DataPacket"));
        assert_eq!(of_ip(last.into()), Some("DataPacket"));
        let host_name = format!("{}01", data_packet.exit_blocks[0]);
        assert_eq!(of_exit(&exit("NYC-001", &host_name)), Some("DataPacket"));
    }

    #[test]
    fn rules_json_shape_and_defaults() {
        let json = json!({"different": true, "excludedEntry": ["DataPacket", "IT7"], "excludedExit": ["M247"]});
        let all = HostingRules::for_test(true, &["IT7", "DataPacket"], &["M247"]);
        assert_eq!(serde_json::to_value(&all).unwrap(), json);
        assert_eq!(serde_json::from_value::<HostingRules>(json).unwrap(), all);
        assert_eq!(
            serde_json::to_string(&HostingRules::default()).unwrap(),
            r#"{"different":false,"excludedEntry":[],"excludedExit":[]}"#
        );
        assert_eq!(serde_json::from_value::<HostingRules>(json!({})).unwrap(), HostingRules::default());
        assert_eq!(
            serde_json::from_value::<HostingRules>(json!({"excludedExit": ["M247"]})).unwrap(),
            HostingRules::for_test(false, &[], &["M247"])
        );
        let twice: HostingRules = serde_json::from_value(json!({"excludedExit": ["b", "a", "b"]})).unwrap();
        assert_eq!(serde_json::to_value(twice).unwrap()["excludedExit"], json!(["a", "b"]));
    }

    /// The small world: relays and exits at A, at B and at no known company, and all rules on A and B.
    #[test]
    fn a_relay_is_left_only_when_an_allowed_pair_exists() {
        fn subsets<T: Clone>(all: &[T]) -> Vec<Vec<T>> {
            all.iter().fold(vec![Vec::new()], |subsets, item| {
                let with_item: Vec<_> = subsets
                    .iter()
                    .map(|subset| [subset.as_slice(), std::slice::from_ref(item)].concat())
                    .collect();
                [subsets, with_item].concat()
            })
        }
        let relays = subsets(&["127.0.0.1", "198.51.100.7", "192.0.2.10"].map(relay));
        let exits = subsets(&[
            exit("exit-a", "xa-tst-wg-001"),
            exit("exit-b", "xb-tst-wg-001"),
            exit("exit-unknown", "unknown"),
        ]);
        let names = subsets(&["Test A", "Test B"]);
        assert_eq!((relays.len(), exits.len(), names.len()), (8, 8, 4));

        for different in [false, true] {
            for (excluded_entry, excluded_exit) in names.iter().flat_map(|entry| names.iter().map(move |exit| (entry, exit))) {
                let rules = HostingRules::for_test(different, excluded_entry, excluded_exit);
                for (relays, exits) in relays.iter().flat_map(|relays| exits.iter().map(move |exits| (relays, exits))) {
                    let pair_allowed = |relay: &OneRelay, exit: &OneExit| rules.allows(of_relay(relay), of_exit(exit));
                    let left = relays_with_exit(&rules, relays.clone(), &exits.iter().collect::<Vec<_>>());
                    let expected: Vec<_> = relays
                        .iter()
                        .filter(|relay| exits.iter().any(|exit| pair_allowed(relay, exit)))
                        .cloned()
                        .collect();
                    assert_eq!(left, expected, "{rules:?}");
                    // Each relay that is left also has an exit in the next step, and each other relay has none.
                    for relay in relays {
                        let allowed = allowed_exits(&rules, relay, exits);
                        assert_eq!(allowed.is_empty(), !left.contains(relay), "{rules:?}");
                        assert!(allowed.iter().all(|exit| pair_allowed(relay, exit)), "{rules:?}");
                        assert_eq!(matches!(allowed, Cow::Borrowed(_)), !rules.is_active(), "a copy only with a rule");
                    }
                }
            }
        }
    }

    #[test]
    fn the_only_new_json_key_is_hosting() {
        #[derive(Serialize)]
        struct One<'a> {
            #[serde(serialize_with = "serialize_exit")]
            exit: &'a OneExit,
            #[serde(serialize_with = "serialize_relay")]
            relay: &'a OneRelay,
        }
        #[derive(Serialize)]
        struct Lists {
            #[serde(serialize_with = "serialize_exit_list")]
            exits: CachedValue<Arc<ExitList>>,
            #[serde(serialize_with = "serialize_relay_list")]
            relays: CachedValue<Arc<Vec<OneRelay>>>,
        }
        let exits = vec![exit("FRA-001", "xb-tst-wg-001"), exit("FRA-002", "unknown")];
        let relays = vec![relay("127.0.0.1"), relay("192.0.2.10")];
        let labelled = |server: Value, hosting: &str| {
            let mut server = server;
            server["hosting"] = json!(hosting);
            server
        };
        let [known_exit, unknown_exit] = [0, 1].map(|i| serde_json::to_value(&exits[i]).unwrap());
        let [known_relay, unknown_relay] = [0, 1].map(|i| serde_json::to_value(&relays[i]).unwrap());
        assert_eq!(known_relay["ip_v4"], "127.0.0.1");

        let known = serde_json::to_value(One { exit: &exits[0], relay: &relays[0] }).unwrap();
        assert_eq!(
            known,
            json!({"exit": labelled(known_exit.clone(), "Test B"), "relay": labelled(known_relay.clone(), "Test A")})
        );
        let unknown = serde_json::to_value(One { exit: &exits[1], relay: &relays[1] }).unwrap();
        assert_eq!(unknown, json!({"exit": unknown_exit, "relay": unknown_relay}));

        let last_updated = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let exit_list = || CachedValue { version: vec![0, 1, 2], last_updated, value: Arc::new(ExitList { exits: exits.clone() }) };
        let relay_list = || CachedValue { version: vec![3, 4, 5], last_updated, value: Arc::new(relays.clone()) };
        let lists = serde_json::to_value(Lists { exits: exit_list(), relays: relay_list() }).unwrap();
        // The plain types, with the label on the one known server of each list.
        let mut expected = json!({"exits": exit_list(), "relays": relay_list()});
        assert_eq!(expected["exits"]["last_updated"], 1_700_000_000);
        assert_eq!(expected["exits"]["value"]["exits"][1], unknown_exit);
        expected["exits"]["value"]["exits"][0] = labelled(known_exit, "Test B");
        expected["relays"]["value"][0] = labelled(known_relay, "Test A");
        assert_eq!(lists, expected);
    }
}
