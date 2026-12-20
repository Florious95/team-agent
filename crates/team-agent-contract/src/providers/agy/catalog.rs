//! The signed-in account determines this read's model IDs, not a static list.
use super::{launcher::*, AgyAdapter, ID, UNVERIFIED};
use crate::contract::{descriptor::CatalogSource, hooks::*, plan::*, types::*};
use crate::host::{
    command::*,
    process::{cwd_matches, fingerprint_file},
};
use std::{collections::BTreeSet, time::Instant};

pub const CATALOG_SOURCE: CatalogSource = CatalogSource {
    arguments: &["models"],
    schema: "agy-models-text-v1",
};

pub fn parse_catalog(bytes: &[u8]) -> Result<Vec<ModelRecord>, ContractError> {
    let invalid = || ContractError::Invalid("agy model catalog");
    let text = std::str::from_utf8(bytes).map_err(|_| invalid())?;
    let mut ids = BTreeSet::new();
    let mut models = Vec::new();
    for (i, row) in text.lines().enumerate() {
        if row.is_empty() || (i == 0 && row == "Fetching available models...") {
            continue;
        }
        let (id, name) = row.split_once('\t').ok_or_else(invalid)?;
        if id.is_empty()
            || !id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
            || name.trim().is_empty()
            || name.chars().any(char::is_control)
        {
            return Err(invalid());
        }
        if !ids.insert(id) {
            return Err(ContractError::AmbiguousModel);
        }
        models.push(ModelRecord {
            id: id.into(),
            efforts: Support::Unverified(UNVERIFIED),
        });
    }
    if models.is_empty() {
        return Err(invalid());
    }
    Ok(models)
}

fn validate(request: &CatalogRequest) -> Result<(), ContractError> {
    request.bounds.validate()?;
    request.native.validate()?;
    require_absolute(&request.executable, "agy catalog executable")?;
    if request.provider.as_str() != ID
        || request.source != CATALOG_SOURCE
        || request
            .executable
            .file_name()
            .is_none_or(|name| name != "agy")
        || request.native.harness != METADATA_HARNESS
        || request.native.ui != METADATA_UI
        || parse_version(request.native.version.as_bytes())
            .as_ref()
            .ok()
            != Some(&request.native.version)
    {
        return Err(ContractError::Mismatch("agy catalog grant"));
    }
    Ok(())
}

pub struct NativeCatalog<R> {
    grant: CatalogRequest,
    runner: R,
    // The shared read port conveys only an exit code. Preserve the bounded
    // native diagnostic for the application that owns this command invocation.
    failure: Option<ProbeError>,
}
impl<R: CommandRunner> NativeCatalog<R> {
    pub fn new(grant: CatalogRequest, runner: R) -> Result<Self, ContractError> {
        validate(&grant)?;
        Ok(Self {
            grant,
            runner,
            failure: None,
        })
    }
    pub fn take_failure(&mut self) -> Option<ProbeError> {
        self.failure.take()
    }
}
impl<R: CommandRunner> BoundedReadHost for NativeCatalog<R> {
    fn read_catalog(&mut self, request: &CatalogRequest) -> Result<ReadOutput, ReadFailure> {
        self.failure = None;
        if *request != self.grant {
            return Err(ReadFailure::Error(ContractError::Mismatch(
                "captured agy catalog request",
            )));
        }
        let started = Instant::now();
        let bounds = request.bounds;
        let remaining = || bounds.deadline.saturating_sub(started.elapsed());
        let mismatch =
            || ReadFailure::Error(ContractError::Mismatch("agy catalog installation/cwd"));
        let verify = || {
            if !cwd_matches(&request.cwd).map_err(|_| mismatch())?
                || fingerprint_file(&request.executable, MAX_IMAGE, remaining())
                    .map_err(|_| mismatch())?
                    != request.native.executable_sha256
            {
                return Err(mismatch());
            }
            Ok(())
        };
        verify()?;
        let command = command(
            &request.executable,
            CATALOG_SOURCE.arguments,
            Some(request.cwd.path.clone()),
            ReadBounds {
                deadline: remaining(),
                ..bounds
            },
        );
        if command.budget.is_zero() {
            return Err(ReadFailure::TimedOut {
                elapsed: started.elapsed(),
            });
        }
        let output = self.runner.run(&command);
        if output.end == CommandEnd::TimedOut || output.elapsed > command.budget {
            return Err(ReadFailure::TimedOut {
                elapsed: started.elapsed().max(output.elapsed),
            });
        }
        if output.end == CommandEnd::OutputLimit
            || output.stdout.len().max(output.stderr.len()) > bounds.max_output_bytes
        {
            return Err(ReadFailure::OutputLimit {
                limit: bounds.max_output_bytes,
            });
        }
        if !output.success() {
            self.failure = Some(command_failure(&output));
            return Err(match (output.end, output.exit_code) {
                (CommandEnd::Exited, Some(code)) => ReadFailure::Exit { code },
                _ => ReadFailure::Unknown(UNVERIFIED),
            });
        }
        verify()?;
        Ok(ReadOutput {
            stdout: output.stdout,
            elapsed: started.elapsed(),
            exit_code: 0,
        })
    }
}

impl CatalogHook for AgyAdapter {
    fn discover(
        &self,
        request: &CatalogRequest,
        host: &mut dyn BoundedReadHost,
    ) -> Result<CatalogObservation, ReadFailure> {
        validate(request).map_err(ReadFailure::Error)?;
        let output = host.read_catalog(request)?;
        if output.elapsed > request.bounds.deadline {
            return Err(ReadFailure::TimedOut {
                elapsed: output.elapsed,
            });
        }
        if output.stdout.len() > request.bounds.max_output_bytes {
            return Err(ReadFailure::OutputLimit {
                limit: request.bounds.max_output_bytes,
            });
        }
        if output.exit_code != 0 {
            return Err(ReadFailure::Exit {
                code: output.exit_code,
            });
        }
        Ok(CatalogObservation {
            provider: request.provider.clone(),
            native: request.native.clone(),
            schema: CATALOG_SOURCE.schema.into(),
            models: parse_catalog(&output.stdout).map_err(ReadFailure::Error)?,
        })
    }
}
