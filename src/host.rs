use anyhow::{Context, Result, bail};
use rand::Rng;
use rand::seq::IndexedRandom;
use scraper::{Html, Selector};
use std::fs;
use std::path::{Path, PathBuf};

const STATUS_URL: &str = "https://apps.cs.utexas.edu/unixlabstatus/";
const FQDN_SUFFIX: &str = ".cs.utexas.edu";
const STATE_DIR: &str = ".utcs-deploy";
const STATE_FILE: &str = "last-host.tsv";

/// Hosts this close to the minimum load stay in the reusable tier.
pub const LOAD_STICKY_MARGIN: f64 = 0.05;

/// An `up` host from the status page. `name` is the short host name.
#[derive(Debug, Clone, PartialEq)]
pub struct LabHost {
    pub name: String,
    pub users: u32,
    pub load: f64,
}

/// Host chosen for this deploy.
#[derive(Debug, Clone, PartialEq)]
pub struct HostChoice {
    pub fqdn: String,
    pub name: String,
    pub users: u32,
    pub load: f64,
    /// True only when the previous host matched this one.
    pub reused: bool,
}

/// Parse `up` hosts from a lab status page, keeping user count and load.
///
/// Rows need exactly five `td` cells. The header, down hosts, and any row
/// whose user count or load does not parse are dropped.
pub fn parse_hosts(html: &str) -> Vec<LabHost> {
    let document = Html::parse_document(html);
    let row_sel = Selector::parse("table tr").unwrap();
    let td_sel = Selector::parse("td").unwrap();

    document
        .select(&row_sel)
        .filter_map(|row| {
            let cells: Vec<_> = row.select(&td_sel).collect();
            if cells.len() != 5 {
                return None;
            }
            let name = cells[0].text().collect::<String>();
            let name = name.trim();
            let status = cells[1].text().collect::<String>();
            if name.is_empty() || name == "Host" || status.trim() != "up" {
                return None;
            }
            let users = cells[3].text().collect::<String>();
            let users = users.trim().parse::<u32>().ok()?;
            let load = cells[4].text().collect::<String>();
            let load = load.trim().parse::<f64>().ok()?;
            Some(LabHost {
                name: name.to_string(),
                users,
                load,
            })
        })
        .collect()
}

/// Select a host from `hosts`.
///
/// The best tier is every host whose load is at most the minimum plus
/// [`LOAD_STICKY_MARGIN`]. When `previous` (a short name or an FQDN) is in
/// that tier, it is returned and `rng` is not used. Otherwise the choice is
/// uniform among the tier members with the fewest users.
pub fn select_host<'a, R: Rng>(
    hosts: &'a [LabHost],
    previous: Option<&str>,
    rng: &mut R,
) -> Result<&'a LabHost> {
    if hosts.is_empty() {
        bail!("no up hosts on the status page");
    }

    let mut min_load = hosts[0].load;
    for host in &hosts[1..] {
        if host.load < min_load {
            min_load = host.load;
        }
    }
    let in_tier = |host: &LabHost| host.load <= min_load + LOAD_STICKY_MARGIN;

    if let Some(previous) = previous {
        if let Some(host) = hosts
            .iter()
            .find(|host| in_tier(host) && host_matches(&host.name, previous))
        {
            return Ok(host);
        }
    }

    let min_users = hosts
        .iter()
        .filter(|host| in_tier(host))
        .map(|host| host.users)
        .min()
        .context("no up hosts on the status page")?;
    let fewest: Vec<&LabHost> = hosts
        .iter()
        .filter(|host| in_tier(host) && host.users == min_users)
        .collect();
    fewest
        .choose(rng)
        .copied()
        .context("no up hosts on the status page")
}

/// Fetch the status page and pick a host for this user and directory pair.
///
/// A missing or unreadable state file means there is no previous host.
pub fn choose(user: &str, local_dir: &Path, remote_dir: &str) -> Result<HostChoice> {
    let hosts = parse_hosts(&fetch_status()?);
    let local_key = canonical_local_dir(local_dir);
    let previous = previous_host(user, &local_key, remote_dir);
    let mut rng = rand::rng();
    let selected = select_host(&hosts, previous.as_deref(), &mut rng)?;
    Ok(into_choice(selected, previous.as_deref()))
}

/// Remember `fqdn` after a successful sync. A write failure is returned.
pub fn remember(user: &str, local_dir: &Path, remote_dir: &str, fqdn: &str) -> Result<()> {
    let path = default_state_path()?;
    let local_key = canonical_local_dir(local_dir);
    upsert_state(&path, user, &local_key, remote_dir, fqdn)
}

fn fetch_status() -> Result<String> {
    reqwest::blocking::get(STATUS_URL)
        .and_then(|response| response.error_for_status())
        .and_then(|response| response.text())
        .context("fetching UTCS unix lab status page")
}

fn fqdn_for(name: &str) -> String {
    format!("{name}{FQDN_SUFFIX}")
}

/// `previous` may be the short name or `{name}.cs.utexas.edu`.
fn host_matches(name: &str, previous: &str) -> bool {
    previous == name || previous.strip_suffix(FQDN_SUFFIX) == Some(name)
}

fn into_choice(host: &LabHost, previous: Option<&str>) -> HostChoice {
    HostChoice {
        fqdn: fqdn_for(&host.name),
        name: host.name.clone(),
        users: host.users,
        load: host.load,
        reused: previous.is_some_and(|previous| host_matches(&host.name, previous)),
    }
}

fn default_state_path() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").context("HOME is not set")?;
    Ok(PathBuf::from(home).join(STATE_DIR).join(STATE_FILE))
}

/// Canonical path when that succeeds; otherwise the path as given.
fn canonical_local_dir(local_dir: &Path) -> String {
    match local_dir.canonicalize() {
        Ok(path) => path.to_string_lossy().into_owned(),
        Err(_) => local_dir.to_string_lossy().into_owned(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct HostRecord {
    user: String,
    local_dir: String,
    remote_dir: String,
    fqdn: String,
}

fn read_state(path: &Path) -> Vec<HostRecord> {
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines().filter_map(parse_state_line).collect()
}

fn parse_state_line(line: &str) -> Option<HostRecord> {
    if line.is_empty() {
        return None;
    }
    let mut fields = line.split('\t');
    let user = fields.next()?;
    let local_dir = fields.next()?;
    let remote_dir = fields.next()?;
    let fqdn = fields.next()?;
    if fields.next().is_some() {
        return None;
    }
    Some(HostRecord {
        user: user.to_string(),
        local_dir: local_dir.to_string(),
        remote_dir: remote_dir.to_string(),
        fqdn: fqdn.to_string(),
    })
}

fn write_state(path: &Path, records: &[HostRecord]) -> Result<()> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    let mut body = String::new();
    for record in records {
        body.push_str(&format!(
            "{}\t{}\t{}\t{}\n",
            record.user, record.local_dir, record.remote_dir, record.fqdn
        ));
    }
    fs::write(path, body).with_context(|| format!("writing {}", path.display()))
}

fn same_key(record: &HostRecord, user: &str, local_dir: &str, remote_dir: &str) -> bool {
    record.user == user && record.local_dir == local_dir && record.remote_dir == remote_dir
}

fn lookup_fqdn<'a>(
    records: &'a [HostRecord],
    user: &str,
    local_dir: &str,
    remote_dir: &str,
) -> Option<&'a str> {
    records
        .iter()
        .find(|record| same_key(record, user, local_dir, remote_dir))
        .map(|record| record.fqdn.as_str())
}

fn upsert_state(
    path: &Path,
    user: &str,
    local_dir: &str,
    remote_dir: &str,
    fqdn: &str,
) -> Result<()> {
    for field in [user, local_dir, remote_dir, fqdn] {
        if field.contains(['\t', '\n', '\r']) {
            bail!("cannot store last host: a field contains a tab or newline");
        }
    }
    let mut records = read_state(path);
    let mut wrote = false;
    records.retain_mut(|record| {
        if !same_key(record, user, local_dir, remote_dir) {
            return true;
        }
        if wrote {
            return false;
        }
        record.fqdn = fqdn.to_string();
        wrote = true;
        true
    });
    if !wrote {
        records.push(HostRecord {
            user: user.to_string(),
            local_dir: local_dir.to_string(),
            remote_dir: remote_dir.to_string(),
            fqdn: fqdn.to_string(),
        });
    }
    write_state(path, &records)
}

fn previous_host(user: &str, local_key: &str, remote_dir: &str) -> Option<String> {
    let path = default_state_path().ok()?;
    let records = read_state(&path);
    lookup_fqdn(&records, user, local_key, remote_dir).map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::SeedableRng;
    use rand::rngs::StdRng;
    use std::collections::BTreeSet;

    fn lab(name: &str, users: u32, load: f64) -> LabHost {
        LabHost {
            name: name.to_string(),
            users,
            load,
        }
    }

    fn fresh_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("utcs-deploy-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// RNG that records every draw. Reuse must leave `calls` at zero.
    struct CountingRng {
        calls: u32,
    }

    impl rand::TryRng for CountingRng {
        type Error = core::convert::Infallible;

        fn try_next_u32(&mut self) -> std::result::Result<u32, Self::Error> {
            self.calls += 1;
            Ok(0)
        }

        fn try_next_u64(&mut self) -> std::result::Result<u64, Self::Error> {
            self.calls += 1;
            Ok(0)
        }

        fn try_fill_bytes(&mut self, dst: &mut [u8]) -> std::result::Result<(), Self::Error> {
            self.calls += 1;
            dst.fill(0);
            Ok(())
        }
    }

    #[test]
    fn parses_up_hosts_with_users_and_load() {
        let html = r#"<table>
            <tr><td colspan="5">Public Linux Workstations</td></tr>
            <tr><td>Host</td><td>Status</td><td>Uptime</td><td>#Users</td><td>Load</td></tr>
            <tr><td> agate </td><td> up </td><td>14:57,</td><td> 3 </td><td> 0.15 </td></tr>
            <tr><td>ruby</td><td>down</td><td>1:00</td><td></td><td></td></tr>
            <tr><td>opal</td><td>up</td><td>1 day</td><td>0</td><td>0.04</td></tr>
            <tr><td>jade</td><td>up</td><td>1 day</td><td>2</td><td>n/a</td></tr>
            <tr><td>onyx</td><td>up</td><td>1 day</td><td>many</td><td>0.01</td></tr>
            <tr><td>short</td><td>up</td><td>1</td></tr>
            <tr><td>topaz</td><td> up </td><td>9 hours</td><td> 12 </td><td> 1.50 </td></tr>
            <tr><td> </td><td>up</td><td>1</td><td>1</td><td>0.00</td></tr>
        </table>"#;
        assert_eq!(
            parse_hosts(html),
            vec![
                lab("agate", 3, 0.15),
                lab("opal", 0, 0.04),
                lab("topaz", 12, 1.50),
            ]
        );
    }

    #[test]
    fn lowest_load_wins_outside_the_margin() {
        // agate has the fewest users, but it sits above min + 0.05.
        let hosts = vec![
            lab("agate", 0, 0.10),
            lab("opal", 9, 0.00),
            lab("topaz", 1, 0.20),
        ];
        for seed in 0..8 {
            let mut rng = StdRng::seed_from_u64(seed);
            let picked = select_host(&hosts, Some("agate"), &mut rng).unwrap();
            assert_eq!(picked.name, "opal");
            let mut rng = StdRng::seed_from_u64(seed);
            let picked = select_host(&hosts, Some("agate.cs.utexas.edu"), &mut rng).unwrap();
            assert_eq!(picked.name, "opal");
        }
    }

    #[test]
    fn reuses_previous_host_inside_the_margin() {
        // sticky is not the minimum load and does not have the fewest users.
        let hosts = vec![
            lab("quiet", 1, 0.00),
            lab("agate", 4, 0.04),
            lab("opal", 2, 0.03),
        ];
        for previous in ["agate", "agate.cs.utexas.edu"] {
            let mut rng = CountingRng { calls: 0 };
            let picked = select_host(&hosts, Some(previous), &mut rng).unwrap();
            assert_eq!(picked.name, "agate");
            assert_eq!(rng.calls, 0, "reuse must not draw from the rng");
        }
    }

    #[test]
    fn drops_previous_host_busier_than_the_margin() {
        // agate has fewer users than the tier, but 0.06 is above min + 0.05.
        let hosts = vec![
            lab("quiet", 2, 0.00),
            lab("agate", 0, 0.06),
            lab("opal", 2, 0.01),
        ];
        let mut seen = BTreeSet::new();
        for seed in 0..16 {
            let mut rng = StdRng::seed_from_u64(seed);
            let picked = select_host(&hosts, Some("agate.cs.utexas.edu"), &mut rng).unwrap();
            assert!(
                picked.name == "quiet" || picked.name == "opal",
                "seed {seed} picked {}",
                picked.name
            );
            seen.insert(picked.name.clone());
        }
        assert_eq!(
            seen.len(),
            2,
            "tie should cover both tier hosts, saw {seen:?}"
        );
    }

    #[test]
    fn no_previous_stays_in_fewest_users_of_best_tier() {
        let hosts = vec![
            lab("busy", 0, 0.50),
            lab("quiet-many", 8, 0.00),
            lab("quiet-a", 2, 0.01),
            lab("quiet-b", 2, 0.05),
            lab("quiet-mid", 4, 0.03),
        ];
        let mut seen = BTreeSet::new();
        for seed in 0..32 {
            let mut rng = StdRng::seed_from_u64(seed);
            let picked = select_host(&hosts, None, &mut rng).unwrap();
            assert!(
                picked.name == "quiet-a" || picked.name == "quiet-b",
                "seed {seed} picked {} (users {}, load {})",
                picked.name,
                picked.users,
                picked.load
            );
            seen.insert(picked.name.clone());
        }
        assert_eq!(
            seen.len(),
            2,
            "uniform choice should hit both fewest-user hosts, saw {seen:?}"
        );
    }

    #[test]
    fn empty_host_list_errors() {
        let mut rng = StdRng::seed_from_u64(1);
        let err = select_host(&[], None, &mut rng).unwrap_err();
        assert!(err.to_string().contains("no up hosts"), "{err}");
    }

    #[test]
    fn choice_reused_only_when_previous_matches() {
        let host = lab("agate", 2, 0.04);
        let fresh = into_choice(&host, None);
        assert_eq!(fresh.fqdn, "agate.cs.utexas.edu");
        assert_eq!(fresh.name, "agate");
        assert_eq!(fresh.users, 2);
        assert_eq!(fresh.load, 0.04);
        assert!(!fresh.reused);
        assert!(into_choice(&host, Some("agate")).reused);
        assert!(into_choice(&host, Some("agate.cs.utexas.edu")).reused);
        assert!(!into_choice(&host, Some("opal")).reused);
        assert!(!into_choice(&host, Some("opal.cs.utexas.edu")).reused);
    }

    #[test]
    fn state_round_trip_updates_one_key() {
        let dir = fresh_dir("state-roundtrip");
        let path = dir.join("nested").join("last-host.tsv");
        assert!(read_state(&path).is_empty());

        upsert_state(
            &path,
            "alice",
            "/work/My App",
            "~/deploy",
            "agate.cs.utexas.edu",
        )
        .unwrap();
        upsert_state(
            &path,
            "alice",
            "/work/My App",
            "~/other",
            "opal.cs.utexas.edu",
        )
        .unwrap();

        assert_eq!(
            read_state(&path),
            vec![
                HostRecord {
                    user: "alice".into(),
                    local_dir: "/work/My App".into(),
                    remote_dir: "~/deploy".into(),
                    fqdn: "agate.cs.utexas.edu".into(),
                },
                HostRecord {
                    user: "alice".into(),
                    local_dir: "/work/My App".into(),
                    remote_dir: "~/other".into(),
                    fqdn: "opal.cs.utexas.edu".into(),
                },
            ]
        );
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "alice\t/work/My App\t~/deploy\tagate.cs.utexas.edu\n\
             alice\t/work/My App\t~/other\topal.cs.utexas.edu\n"
        );

        upsert_state(
            &path,
            "alice",
            "/work/My App",
            "~/deploy",
            "topaz.cs.utexas.edu",
        )
        .unwrap();
        let records = read_state(&path);
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].remote_dir, "~/deploy");
        assert_eq!(records[0].fqdn, "topaz.cs.utexas.edu");
        assert_eq!(records[1].remote_dir, "~/other");
        assert_eq!(records[1].fqdn, "opal.cs.utexas.edu");
        assert_eq!(
            lookup_fqdn(&records, "alice", "/work/My App", "~/deploy"),
            Some("topaz.cs.utexas.edu")
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn malformed_state_keeps_valid_rows_and_unreadable_is_empty() {
        let dir = fresh_dir("state-bad");
        let missing = dir.join("missing.tsv");
        assert!(read_state(&missing).is_empty());
        assert!(!missing.exists());

        let mixed = dir.join("mixed.tsv");
        fs::write(
            &mixed,
            "not-enough-columns\n\
             alice\t/work/app\t~/deploy\tagate.cs.utexas.edu\n\
             \n\
             bob\tonly-two\n\
             carol\t/a\t~/b\textra\tfifth\n",
        )
        .unwrap();
        let records = read_state(&mixed);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].user, "alice");
        assert_eq!(records[0].fqdn, "agate.cs.utexas.edu");

        let as_dir = dir.join("dir-not-file");
        fs::create_dir_all(&as_dir).unwrap();
        assert!(read_state(&as_dir).is_empty());

        let path = dir.join("last-host.tsv");
        let err =
            upsert_state(&path, "alice", "/work/a", "has\ttab", "agate.cs.utexas.edu").unwrap_err();
        assert!(err.to_string().contains("tab or newline"), "{err}");
        assert!(!path.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn canonical_local_dir_falls_back_when_missing() {
        let missing = fresh_dir("canon-missing").join("no-such-project");
        assert_eq!(
            canonical_local_dir(&missing),
            missing.to_string_lossy().into_owned()
        );
        let _ = fs::remove_dir_all(missing.parent().unwrap());
    }

    #[test]
    fn canonical_local_dir_resolves_existing_directory() {
        let dir = fresh_dir("canon");
        assert_eq!(
            canonical_local_dir(&dir),
            dir.canonicalize().unwrap().to_string_lossy().into_owned()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_state_path_is_under_home() {
        let home = std::env::var_os("HOME").expect("HOME");
        assert_eq!(
            default_state_path().unwrap(),
            PathBuf::from(home)
                .join(".utcs-deploy")
                .join("last-host.tsv")
        );
    }
}
