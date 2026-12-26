use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use landlock::{
    ABI, Access, AccessFs, AccessNet, BitFlags, NetPort, PathBeneath, Ruleset, RulesetAttr,
    RulesetCreated, RulesetCreatedAttr, Scope,
};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Policy {
    pub read: Vec<PathBuf>,
    pub execute: Vec<PathBuf>,
    pub write: Vec<PathBuf>,
    pub connect_ports: Vec<u16>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LandlockMode {
    #[default]
    Auto,
    Off,
    Require,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Enforced {
    pub disabled: bool,
    pub abi: Option<u32>,
    pub files_enforced: bool,
    pub network_enforced: bool,
    pub scope_enforced: bool,
    pub skipped: Vec<PathBuf>,
}

impl fmt::Display for Enforced {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.disabled {
            return formatter.write_str("landlock: disabled (off)");
        }
        let abi = match self.abi {
            Some(value) => value.to_string(),
            None => "none".to_owned(),
        };
        let skipped = if self.skipped.is_empty() {
            "none".to_owned()
        } else {
            self.skipped
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<String>>()
                .join(",")
        };
        write!(
            formatter,
            "landlock: abi={abi} files={} network={} scope={} skipped={skipped}",
            self.files_enforced, self.network_enforced, self.scope_enforced
        )
    }
}

const CANDIDATES: [(ABI, u32); 6] = [
    (ABI::V6, 6),
    (ABI::V5, 5),
    (ABI::V4, 4),
    (ABI::V3, 3),
    (ABI::V2, 2),
    (ABI::V1, 1),
];

pub fn enforce(policy: &Policy, mode: LandlockMode) -> io::Result<Enforced> {
    if mode == LandlockMode::Off {
        return Ok(Enforced {
            disabled: true,
            abi: None,
            files_enforced: false,
            network_enforced: false,
            scope_enforced: false,
            skipped: Vec::new(),
        });
    }
    let (read, mut skipped) = split_existing(&policy.read);
    let (execute, skipped_execute) = split_existing(&policy.execute);
    let (write, skipped_write) = split_existing(&policy.write);
    skipped.extend(skipped_execute);
    skipped.extend(skipped_write);
    let mut last_error: Option<io::Error> = None;
    for (abi, abi_number) in CANDIDATES {
        let mut ruleset = match Ruleset::default().handle_access(AccessFs::from_all(abi)) {
            Ok(ruleset) => ruleset,
            Err(error) => {
                last_error = Some(io::Error::other(error));
                continue;
            }
        };
        if abi_number >= 4 {
            match ruleset.handle_access(AccessNet::from_all(abi)) {
                Ok(next) => ruleset = next,
                Err(error) => {
                    last_error = Some(io::Error::other(error));
                    continue;
                }
            }
        }
        if abi_number >= 6 {
            match ruleset.scope(Scope::Signal | Scope::AbstractUnixSocket) {
                Ok(next) => ruleset = next,
                Err(error) => {
                    last_error = Some(io::Error::other(error));
                    continue;
                }
            }
        }
        let mut created: Option<RulesetCreated> = match ruleset.create() {
            Ok(created) => Some(created),
            Err(error) => {
                last_error = Some(io::Error::other(error));
                continue;
            }
        };
        let mut file_rules = 0_usize;
        let mut add_error: Option<io::Error> = None;
        for path in &read {
            let Some(current) = created.take() else {
                break;
            };
            match add_path_rule(current, path, AccessFs::from_read(abi)) {
                Ok(next) => {
                    created = Some(next);
                    file_rules = file_rules.saturating_add(1);
                }
                Err(error) => {
                    if mode == LandlockMode::Require {
                        return Err(error);
                    }
                    add_error = Some(error);
                    break;
                }
            }
        }
        if add_error.is_none() {
            for path in &execute {
                let Some(current) = created.take() else {
                    break;
                };
                let access = AccessFs::from_read(abi) | AccessFs::Execute;
                match add_path_rule(current, path, access) {
                    Ok(next) => {
                        created = Some(next);
                        file_rules = file_rules.saturating_add(1);
                    }
                    Err(error) => {
                        if mode == LandlockMode::Require {
                            return Err(error);
                        }
                        add_error = Some(error);
                        break;
                    }
                }
            }
        }
        if add_error.is_none() {
            for path in &write {
                let Some(current) = created.take() else {
                    break;
                };
                let access = AccessFs::from_read(abi) | AccessFs::from_write(abi);
                match add_path_rule(current, path, access) {
                    Ok(next) => {
                        created = Some(next);
                        file_rules = file_rules.saturating_add(1);
                    }
                    Err(error) => {
                        if mode == LandlockMode::Require {
                            return Err(error);
                        }
                        add_error = Some(error);
                        break;
                    }
                }
            }
        }
        if add_error.is_none() && abi_number >= 4 {
            for port in &policy.connect_ports {
                let Some(current) = created.take() else {
                    break;
                };
                let rule = NetPort::new(*port, AccessNet::ConnectTcp);
                match current.add_rule(rule) {
                    Ok(next) => created = Some(next),
                    Err(error) => {
                        if mode == LandlockMode::Require {
                            return Err(io::Error::other(error));
                        }
                        add_error = Some(io::Error::other(error));
                        break;
                    }
                }
            }
        }
        if let Some(error) = add_error {
            last_error = Some(error);
            continue;
        }
        let Some(created) = created else {
            continue;
        };
        match created.restrict_self() {
            Ok(_) => {
                let files_enforced = file_rules > 0;
                let network_enforced = abi_number >= 4;
                let scope_enforced = abi_number >= 6;
                if mode == LandlockMode::Require && (!files_enforced || !network_enforced) {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "landlock require: files and TCP enforcement unavailable",
                    ));
                }
                return Ok(Enforced {
                    disabled: false,
                    abi: Some(abi_number),
                    files_enforced,
                    network_enforced,
                    scope_enforced,
                    skipped,
                });
            }
            Err(error) => {
                if mode == LandlockMode::Require {
                    return Err(io::Error::other(error));
                }
                return Ok(Enforced {
                    disabled: false,
                    abi: Some(abi_number),
                    files_enforced: false,
                    network_enforced: false,
                    scope_enforced: false,
                    skipped,
                });
            }
        }
    }
    match mode {
        LandlockMode::Require => {
            Err(last_error.unwrap_or_else(|| io::Error::other("landlock is unavailable")))
        }
        _ => Ok(Enforced {
            disabled: false,
            abi: None,
            files_enforced: false,
            network_enforced: false,
            scope_enforced: false,
            skipped,
        }),
    }
}

fn split_existing(paths: &[PathBuf]) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut existing = Vec::new();
    let mut missing = Vec::new();
    for path in paths {
        if fs::metadata(path).is_ok() {
            existing.push(path.clone());
        } else {
            missing.push(path.clone());
        }
    }
    (existing, missing)
}

fn add_path_rule(
    created: RulesetCreated,
    path: &Path,
    access: BitFlags<AccessFs, u64>,
) -> io::Result<RulesetCreated> {
    let file = fs::File::open(path)?;
    let rule = PathBeneath::new(&file, access);
    created.add_rule(rule).map_err(io::Error::other)
}
