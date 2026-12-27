use std::fmt;
use std::io;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};

use landlock::{
    ABI, Access, AccessFs, AccessNet, BitFlags, CompatLevel, Compatible, LandlockStatus, NetPort,
    PathBeneath, RestrictionStatus, Ruleset, RulesetAttr, RulesetCreated, RulesetCreatedAttr,
    RulesetStatus, Scope,
};
use rustix::fs::{FileType, Mode, OFlags};

pub use crate::config::LandlockMode;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Policy {
    pub read: Vec<PathBuf>,
    /// Only normal files, never what a link points to: somebody else can change these names.
    pub read_files: Vec<PathBuf>,
    pub execute: Vec<PathBuf>,
    pub write: Vec<PathBuf>,
    pub write_files: Vec<PathBuf>,
    pub connect_ports: Vec<u16>,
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

struct PathRule {
    path: PathBuf,
    fd: OwnedFd,
    access: BitFlags<AccessFs>,
}

pub fn enforce(policy: &Policy, mode: LandlockMode) -> io::Result<Enforced> {
    enforce_with_output(policy, None, mode)
}

pub fn enforce_with_output(
    policy: &Policy,
    output: Option<&Path>,
    mode: LandlockMode,
) -> io::Result<Enforced> {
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

    let mut skipped = Vec::new();
    let read = open_paths(
        &policy.read,
        AccessFs::ReadFile | AccessFs::ReadDir,
        &mut skipped,
    );
    let read_files = open_all(
        &policy.read_files,
        AccessFs::ReadFile.into(),
        open_normal_file,
        &mut skipped,
    );
    let execute = open_paths(
        &policy.execute,
        AccessFs::ReadFile | AccessFs::Execute,
        &mut skipped,
    );
    let write = open_paths(
        &policy.write,
        AccessFs::ReadFile
            | AccessFs::ReadDir
            | AccessFs::WriteFile
            | AccessFs::Truncate
            | AccessFs::MakeReg
            | AccessFs::MakeDir
            | AccessFs::RemoveFile
            | AccessFs::RemoveDir,
        &mut skipped,
    );
    let output = open_paths(
        output.map(Path::to_path_buf).as_slice(),
        AccessFs::WriteFile | AccessFs::Truncate | AccessFs::MakeReg,
        &mut skipped,
    );
    let write_files = open_paths(
        &policy.write_files,
        AccessFs::WriteFile.into(),
        &mut skipped,
    );

    let initial_compatibility = if mode == LandlockMode::Require {
        CompatLevel::HardRequirement
    } else {
        CompatLevel::BestEffort
    };
    let ruleset = Ruleset::default()
        .set_compatibility(initial_compatibility)
        .handle_access(AccessFs::from_all(ABI::V4))
        .map_err(io::Error::other)?
        .handle_access(AccessNet::from_all(ABI::V4))
        .map_err(io::Error::other)?
        .set_compatibility(CompatLevel::BestEffort)
        .handle_access(AccessFs::from_all(ABI::V10))
        .map_err(io::Error::other)?
        .handle_access(AccessNet::from_all(ABI::V10))
        .map_err(io::Error::other)?
        .scope(Scope::from_all(ABI::V10))
        .map_err(io::Error::other)?;
    let mut created = ruleset.create().map_err(io::Error::other)?;

    for rule in [read, read_files, execute, write, output, write_files]
        .into_iter()
        .flatten()
    {
        created = add_path_rule(created, rule, mode, &mut skipped)?;
    }
    for port in &policy.connect_ports {
        let tcp = BitFlags::<AccessNet>::from(AccessNet::ConnectTcp);
        let access = if *port == 53 {
            tcp | AccessNet::ConnectSendUdp
        } else {
            tcp
        };
        created = add_net_rule(created, *port, access, mode)?;
    }
    created = add_net_rule(created, 0, AccessNet::BindUdp.into(), mode)?;

    let status = created.restrict_self().map_err(io::Error::other)?;
    let enforced = enforced_from_status(status, skipped);
    if mode == LandlockMode::Require && (!enforced.files_enforced || !enforced.network_enforced) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "landlock require: files and TCP enforcement unavailable",
        ));
    }
    Ok(enforced)
}

fn open_paths(
    paths: &[PathBuf],
    access: BitFlags<AccessFs>,
    skipped: &mut Vec<PathBuf>,
) -> Vec<PathRule> {
    open_all(paths, access, |path| open(path, OFlags::empty()), skipped)
}

fn open_all(
    paths: &[PathBuf],
    access: BitFlags<AccessFs>,
    open: impl Fn(&Path) -> io::Result<OwnedFd>,
    skipped: &mut Vec<PathBuf>,
) -> Vec<PathRule> {
    let mut opened = Vec::new();
    for path in paths {
        match open(path) {
            Ok(fd) => opened.push(PathRule {
                path: path.clone(),
                fd,
                access,
            }),
            Err(_) => skipped.push(path.clone()),
        }
    }
    opened
}

fn open(path: &Path, flags: OFlags) -> io::Result<OwnedFd> {
    let flags = flags | OFlags::PATH | OFlags::CLOEXEC;
    Ok(rustix::fs::open(path, flags, Mode::empty())?)
}

fn open_normal_file(path: &Path) -> io::Result<OwnedFd> {
    let file = open(path, OFlags::NOFOLLOW)?;
    let kind = FileType::from_raw_mode(rustix::fs::fstat(&file)?.st_mode);
    if kind != FileType::RegularFile {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(file)
}

fn add_path_rule(
    created: RulesetCreated,
    rule: PathRule,
    mode: LandlockMode,
    skipped: &mut Vec<PathBuf>,
) -> io::Result<RulesetCreated> {
    let PathRule { path, fd, access } = rule;
    let candidate = created.try_clone().map_err(io::Error::other)?;
    match candidate.add_rule(PathBeneath::new(fd, access)) {
        Ok(next) => Ok(next),
        Err(error) if mode == LandlockMode::Require => Err(io::Error::other(error)),
        Err(_) => {
            skipped.push(path);
            Ok(created)
        }
    }
}

fn add_net_rule(
    created: RulesetCreated,
    port: u16,
    access: BitFlags<AccessNet>,
    mode: LandlockMode,
) -> io::Result<RulesetCreated> {
    let candidate = created.try_clone().map_err(io::Error::other)?;
    match candidate.add_rule(NetPort::new(port, access)) {
        Ok(next) => Ok(next),
        Err(error) if mode == LandlockMode::Require => Err(io::Error::other(error)),
        Err(_) => Ok(created),
    }
}

fn enforced_from_status(status: RestrictionStatus, skipped: Vec<PathBuf>) -> Enforced {
    let ruleset_enforced = status.ruleset != RulesetStatus::NotEnforced;
    match status.landlock {
        LandlockStatus::Available { effective_abi, .. } => {
            let available = ruleset_enforced && effective_abi != ABI::Unsupported;
            Enforced {
                disabled: false,
                abi: (effective_abi != ABI::Unsupported).then_some(effective_abi as u32),
                files_enforced: available,
                network_enforced: available && effective_abi >= ABI::V4,
                scope_enforced: available && effective_abi >= ABI::V6,
                skipped,
            }
        }
        LandlockStatus::NotEnabled | LandlockStatus::NotImplemented => Enforced {
            disabled: false,
            abi: None,
            files_enforced: false,
            network_enforced: false,
            scope_enforced: false,
            skipped,
        },
    }
}
