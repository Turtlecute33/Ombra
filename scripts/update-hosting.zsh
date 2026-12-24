#!/bin/zsh
# Writes rust/obscura-core/src/hosting_table.rs: the hosting company of each exit (by the block of its Mullvad
# host name) and of the networks where the entry relays are (by address). The core uses the table for the
# hosting rules (Ombra patch P53). Run it before each release, then run the host tests and look at the diff.
# It contacts two hosts and sends no parameter that identifies the sender:
#   api.mullvad.net  the public server list (host name, provider, address)
#   stat.ripe.net    the prefixes that the networks in RELAY_NETWORKS announce
# The settings of the user contain company names. Thus the script stops when a name appears or disappears, or
# when a block of the old table gets another company or has no single company any more. Check the changes that
# it prints, then run it with --accept. Then run the host tests: when the contract test fails, write its fixture
# again (rust/obscura-core/src/kotlin_contract_test.rs).
# Needs curl and python3.
set -euo pipefail

readonly REPO_DIR=${0:A:h:h}
readonly TABLE=$REPO_DIR/rust/obscura-core/src/hosting_table.rs
readonly MULLVAD_URL=https://api.mullvad.net/www/relays/wireguard/
readonly RIPE_URL='https://stat.ripe.net/data/announced-prefixes/data.json?resource=AS'
# Company -> AS numbers: the networks where entry relays are reported. A company that is also a Mullvad provider
# must have the name that Mullvad uses.
typeset -rA RELAY_NETWORKS=(
  DataPacket '212238 60068'
  IT7        '25820'
)

die() { print -u2 -- "error: $*"; exit 1 }

# Replaces dst only when the content changed.
install_if_changed() {
  local src=$1 dst=$2
  if cmp -s $src $dst; then rm -f $src; else mv -f $src $dst; fi
}

download() { curl --fail --silent --show-error --proto '=https' --connect-timeout 15 --max-time 120 --output $2 -- $1 }

accept=0
case "$#:${1:-}" in
  0:) ;;
  1:--accept) accept=1 ;;
  *) die "usage: ${0:t} [--accept]" ;;
esac
command -v curl >/dev/null || die "curl missing"
command -v python3 >/dev/null || die "python3 missing"
tmp=$(mktemp -d)
trap 'rm -rf $tmp' EXIT

download $MULLVAD_URL $tmp/mullvad.json || die "no server list from api.mullvad.net"
networks=()
for company in ${(ok)RELAY_NETWORKS}; do
  for as_number in ${=RELAY_NETWORKS[$company]}; do
    download $RIPE_URL$as_number $tmp/as$as_number.json || die "no prefixes of AS$as_number from stat.ripe.net"
    networks+=($company $as_number $tmp/as$as_number.json)
  done
done

python3 -I - $accept $TABLE $tmp/hosting_table.rs $tmp/mullvad.json $networks <<'EOF'
import datetime, ipaddress, json, os, re, sys
from collections import defaultdict

accept, table_path, out_path, mullvad_path, *networks = sys.argv[1:]

MIN_SERVERS = 300
# For each AS number: about half of the IPv4 prefixes that it announced on 2026-12-24.
MIN_PREFIXES = {"212238": 2000, "60068": 200, "25820": 100}
HOST_NAME = re.compile(r"[a-z]{2}-[a-z]{3}-wg-[0-9]{3}")
# The names go into Rust source, so only plain characters.
COMPANY_NAME = re.compile(r"[A-Za-z0-9][A-Za-z0-9 .&_-]{0,39}")
DATE_LINE = re.compile(r"^// Date: .*\n", re.MULTILINE)
WIDTH = 140

def die(message):
    sys.exit(f"error: {message}")

def load(path):
    with open(path, encoding="utf-8") as f:
        return json.load(f)

def company_name(name):
    if not isinstance(name, str) or not COMPANY_NAME.fullmatch(name):
        die(f"unexpected company name {name!r}")
    return name

# Exit side: the block of each Mullvad host name.
servers = load(mullvad_path)
if len(servers) < MIN_SERVERS:
    die(f"only {len(servers)} Mullvad servers")
providers_of_block = defaultdict(set)
for server in servers:
    if not HOST_NAME.fullmatch(server["hostname"]):
        die(f"unexpected host name {server['hostname']!r}")
    providers_of_block[server["hostname"][:-2]].add(company_name(server["provider"]))
blocks = {}
for block, providers in sorted(providers_of_block.items()):
    if len(providers) == 1:
        blocks[block] = min(providers)
    else:
        print(f"warning: block {block} has more than one company and is left out: {', '.join(sorted(providers))}", file=sys.stderr)

# Relay side: the IPv4 prefixes of each network.
announced = defaultdict(set)
for name, as_number, path in zip(networks[0::3], networks[1::3], networks[2::3]):
    answer = load(path)
    if answer.get("status") != "ok" or str(answer["data"]["resource"]).removeprefix("AS") != as_number:
        die(f"unexpected answer for AS{as_number}")
    found = [ipaddress.ip_network(entry["prefix"]) for entry in answer["data"]["prefixes"]]
    found = [prefix for prefix in found if prefix.version == 4]
    # An AS number without a minimum is an error in this script.
    if len(found) < MIN_PREFIXES[as_number]:
        die(f"only {len(found)} IPv4 prefixes for AS{as_number}")
    announced[company_name(name)].update(found)
prefixes = {name: list(ipaddress.collapse_addresses(found)) for name, found in announced.items()}

# In this order, prefixes that overlap are neighbours, because the prefixes of one company do not overlap.
in_order = sorted((prefix, name) for name, found in prefixes.items() for prefix in found)
for (prefix, name), (next_prefix, next_name) in zip(in_order, in_order[1:]):
    if prefix.overlaps(next_prefix):
        die(f"{prefix} of {name} and {next_prefix} of {next_name} overlap")

# A company must have the same name on the two hops, or "different companies" is wrong.
for server in servers:
    address = ipaddress.ip_address(server["ipv4_addr_in"])
    for prefix, name in in_order:
        if address in prefix and name != server["provider"]:
            die(f"{server['hostname']} is at {server['provider']}, but its address is in {prefix} of {name}")

def rust_list(entries, indent):
    """The entries of a Rust slice, as many on each line as WIDTH allows."""
    lines = []
    for entry in entries:
        if lines and len(lines[-1]) + 1 + len(entry) + 1 <= WIDTH:
            lines[-1] += f" {entry},"
        else:
            lines.append(f"{indent}{entry},")
    return "".join(f"{line}\n" for line in lines)

def rust_slice(entries):
    return f"&[\n{rust_list(entries, ' ' * 12)}        ]" if entries else "&[]"

names = sorted(set(blocks.values()) | set(prefixes))
companies = []
for name in names:
    exit_blocks = [f'"{block}"' for block, company in blocks.items() if company == name]
    relay_prefixes = [
        f"([{', '.join(str(octet) for octet in prefix.network_address.packed)}], {prefix.prefixlen})" for prefix in prefixes.get(name, [])
    ]
    companies.append(
        f'    Company {{\n        name: "{name}",\n        exit_blocks: {rust_slice(exit_blocks)},\n'
        f"        relay_prefixes: {rust_slice(relay_prefixes)},\n    }},\n"
    )
table = f"""// Generated by scripts/update-hosting.zsh. Do not edit.
// Date: {datetime.date.today().isoformat()}
// Sources: the Mullvad server list (api.mullvad.net) and the announced prefixes of the relay networks (stat.ripe.net).

/// A hosting company (Ombra patch P53). `exit_blocks`: the Mullvad host names without their last two characters.
/// `relay_prefixes`: the IPv4 networks where entry relays can be, as address and prefix length.
pub(super) struct Company {{
    pub name: &'static str,
    pub exit_blocks: &'static [&'static str],
    pub relay_prefixes: &'static [([u8; 4], u8)],
}}

#[rustfmt::skip]
pub(super) const COMPANIES: &[Company] = &[
{''.join(companies)}];
"""

old_table = ""
if os.path.exists(table_path):
    with open(table_path, encoding="utf-8") as f:
        old_table = f.read()
    old_blocks, old_names, name = {}, set(), None
    for token in re.finditer(r'name: "([^"]*)"|"([a-z]{2}-[a-z]{3}-wg-[0-9])"', old_table):
        if token[1] is not None:
            name = token[1]
            old_names.add(name)
        else:
            old_blocks[token[2]] = name
    if not old_names:
        die(f"no company in {table_path}")
    changes = [f"new company: {name}" for name in sorted(set(names) - old_names)]
    changes += [f"company is gone: {name}" for name in sorted(old_names - set(names))]
    # From the old side, so that a block that moved, got a second company or is gone shows.
    changes += [
        f"block {block}: {company} -> {blocks.get(block, 'no single company')}" for block, company in old_blocks.items() if blocks.get(block) != company
    ]
    for change in changes:
        print(change)
    if changes and accept != "1":
        die("the companies changed; user settings contain their names. Check the changes, then run with --accept")

# The date alone is no change.
same = DATE_LINE.sub("", old_table) == DATE_LINE.sub("", table)
with open(out_path, "w", encoding="utf-8") as out:
    out.write(old_table if same else table)
print(f"{len(names)} companies, {len(blocks)} blocks of {len(servers)} exits, "
      + ", ".join(f"{len(found)} prefixes of {name}" for name, found in sorted(prefixes.items())))
EOF

install_if_changed $tmp/hosting_table.rs $TABLE
print -- "${TABLE#$REPO_DIR/}: $(stat -f %z $TABLE) bytes"
