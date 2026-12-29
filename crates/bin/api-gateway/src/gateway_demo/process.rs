#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProcessRole {
    Combined,
    Api,
    Worker,
}

impl ProcessRole {
    pub(crate) fn load() -> anyhow::Result<Self> {
        match std::env::var("TOKENCRAFT_PROCESS_ROLE").as_deref() {
            Err(std::env::VarError::NotPresent) | Ok("combined") => Ok(Self::Combined),
            Ok("api") => Ok(Self::Api),
            Ok("worker") => Ok(Self::Worker),
            _ => anyhow::bail!("set TOKENCRAFT_PROCESS_ROLE to combined, api, or worker"),
        }
    }

    pub(super) fn serves_api(self) -> bool {
        matches!(self, Self::Api | Self::Combined)
    }

    pub(super) fn runs_workers(self) -> bool {
        matches!(self, Self::Worker | Self::Combined)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WorkerLanes {
    All,
    Requests,
    Workflows,
}

impl WorkerLanes {
    pub(super) fn load(role: ProcessRole) -> anyhow::Result<Self> {
        let name = "TOKENCRAFT_WORKER_LANES";
        let lanes = match std::env::var(name).as_deref() {
            Err(std::env::VarError::NotPresent) | Ok("all") => Self::All,
            Ok("requests") => Self::Requests,
            Ok("workflows") => Self::Workflows,
            _ => anyhow::bail!("set {name} to all, requests, or workflows"),
        };
        anyhow::ensure!(
            lanes == Self::All || role == ProcessRole::Worker,
            "specialized {name} requires TOKENCRAFT_PROCESS_ROLE=worker",
        );
        Ok(lanes)
    }

    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Requests => "requests",
            Self::Workflows => "workflows",
        }
    }
}
