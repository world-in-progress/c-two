use anyhow::{Result, anyhow};
use clap::{Args, Subcommand};
use std::io::{self, Read};
use std::path::PathBuf;
use std::process::Command as ProcessCommand;

#[derive(Debug, Args)]
pub struct ContractArgs {
    #[command(subcommand)]
    pub command: ContractCommand,
}

#[derive(Debug, Subcommand)]
pub enum ContractCommand {
    /// Generate SDK artifacts from a portable descriptor.
    Codegen(CodegenArgs),
    /// Report portable-contract diagnostics for a Python CRM class.
    Diagnose(PythonDiagnoseArgs),
    /// Export a portable descriptor from a Python CRM class.
    Export(PythonExportArgs),
    /// Derive a route-independent release reference from a portable descriptor.
    ReleaseRef(ReleaseRefArgs),
    /// Validate a portable c-two.contract.v2 descriptor.
    Validate(ValidateArgs),
}

#[derive(Debug, Args)]
pub struct ValidateArgs {
    /// Descriptor JSON path, or "-" to read from stdin.
    pub path: String,
}

#[derive(Debug, Args)]
pub struct ReleaseRefArgs {
    /// Descriptor JSON path, or "-" to read from stdin.
    pub path: String,
    /// Write release-reference JSON to this file instead of stdout.
    #[arg(long)]
    pub out: Option<String>,
    /// Pretty-print release-reference JSON.
    #[arg(long)]
    pub pretty: bool,
}

#[derive(Debug, Args)]
pub struct CodegenArgs {
    #[command(subcommand)]
    pub command: CodegenCommand,
}

#[derive(Debug, Args)]
pub struct PythonDiagnoseArgs {
    /// Python CRM class target as module:ClassName.
    pub target: String,
    /// Python executable used for import/reflection. Defaults to C2_PYTHON or python3.
    #[arg(long)]
    pub python: Option<String>,
    /// Limit diagnostics to one CRM method; repeatable.
    #[arg(long = "method")]
    pub methods: Vec<String>,
    /// Write diagnostics JSON to this file instead of stdout.
    #[arg(long)]
    pub out: Option<String>,
    /// Pretty-print diagnostics JSON.
    #[arg(long)]
    pub pretty: bool,
}

#[derive(Debug, Subcommand)]
pub enum CodegenCommand {
    /// Generate a Rust contract project tree.
    Rust(CodegenTargetArgs),
    /// Generate a Python contract project tree.
    Python(CodegenTargetArgs),
    /// Generate a TypeScript contract project tree.
    Typescript(CodegenTargetArgs),
    /// Generate a Java contract project tree.
    Java(CodegenTargetArgs),
}

#[derive(Debug, Args)]
pub struct CodegenTargetArgs {
    /// Descriptor JSON path, or "-" to read from stdin.
    pub path: String,
    /// Publish the complete generated artifact tree at this absent destination.
    #[arg(long)]
    pub out_dir: PathBuf,
}

#[derive(Debug, Args)]
pub struct PythonExportArgs {
    /// Python CRM class target as module:ClassName.
    pub target: String,
    /// Python executable used for import/reflection. Defaults to C2_PYTHON or python3.
    #[arg(long)]
    pub python: Option<String>,
    /// Limit export to one CRM method; repeatable.
    #[arg(long = "method")]
    pub methods: Vec<String>,
    /// Write descriptor JSON to this file instead of stdout.
    #[arg(long)]
    pub out: Option<String>,
    /// Pretty-print descriptor JSON.
    #[arg(long)]
    pub pretty: bool,
}

pub fn run(args: ContractArgs) -> Result<()> {
    match args.command {
        ContractCommand::Codegen(args) => codegen(args),
        ContractCommand::Diagnose(args) => diagnose(args),
        ContractCommand::Export(args) => export(args),
        ContractCommand::ReleaseRef(args) => release_ref(args),
        ContractCommand::Validate(args) => validate(&args.path),
    }
}

fn diagnose(args: PythonDiagnoseArgs) -> Result<()> {
    let mut py_args = vec![
        "-m".to_string(),
        "c_two.cli.contract".to_string(),
        "diagnose".to_string(),
        args.target,
    ];
    for method in args.methods {
        py_args.push("--method".to_string());
        py_args.push(method);
    }
    if args.pretty {
        py_args.push("--pretty".to_string());
    }
    let payload = run_python_contract(args.python.as_deref(), &py_args)?;
    validate_diagnostic_payload(&payload)?;
    write_payload(&payload, args.out.as_deref())
}

fn validate(path: &str) -> Result<()> {
    let payload = read_payload(path)?;
    let release = admit_contract_once(payload.as_bytes())?;
    let digest = release.descriptor_sha256();
    let label = if path == "-" { "stdin" } else { path };
    println!("{label}: valid c-two.contract.v2 sha256={digest}");
    Ok(())
}

fn release_ref(args: ReleaseRefArgs) -> Result<()> {
    let payload = read_payload(&args.path)?;
    let release = admit_contract_once(payload.as_bytes())?;
    let compact = release
        .reference()
        .to_canonical_json()
        .map_err(|error| anyhow!("{error}"))?;
    let output = if args.pretty {
        let value: serde_json::Value = serde_json::from_str(&compact)
            .map_err(|error| anyhow!("release reference serialization failed: {error}"))?;
        serde_json::to_string_pretty(&value)
            .map(|value| value + "\n")
            .map_err(|error| anyhow!("release reference serialization failed: {error}"))?
    } else {
        compact
    };
    write_payload(&output, args.out.as_deref())
}

fn codegen(args: CodegenArgs) -> Result<()> {
    let (target, args) = match args.command {
        CodegenCommand::Rust(args) => (c2_codegen::ContractCodegenTarget::Rust, args),
        CodegenCommand::Python(args) => (c2_codegen::ContractCodegenTarget::Python, args),
        CodegenCommand::Typescript(args) => (c2_codegen::ContractCodegenTarget::TypeScript, args),
        CodegenCommand::Java(args) => (c2_codegen::ContractCodegenTarget::Java, args),
    };
    let payload = read_payload(&args.path)?;
    let release = admit_contract_once(payload.as_bytes())?;
    let artifacts = c2_codegen::compile_contract_artifacts(
        &release,
        target,
        &c2_codegen::ContractCodegenOptions::default(),
    )
    .map_err(|error| anyhow!("{error}"))?;
    artifacts
        .publish_new_tree(&args.out_dir)
        .map_err(|error| anyhow!("{error}"))
}

fn admit_contract_once(payload: &[u8]) -> Result<c2_contract::ContractRelease> {
    c2_contract::ContractRelease::from_descriptor_json(payload).map_err(|error| anyhow!("{error}"))
}

fn export(args: PythonExportArgs) -> Result<()> {
    let mut py_args = vec![
        "-m".to_string(),
        "c_two.cli.contract".to_string(),
        "export".to_string(),
        args.target,
    ];
    for method in args.methods {
        py_args.push("--method".to_string());
        py_args.push(method);
    }
    if args.pretty {
        py_args.push("--pretty".to_string());
    }
    let payload = run_python_contract(args.python.as_deref(), &py_args)?;
    validate_descriptor_payload(&payload)?;
    write_payload(&payload, args.out.as_deref())
}

fn run_python_contract(python: Option<&str>, args: &[String]) -> Result<String> {
    let python = python
        .map(ToOwned::to_owned)
        .or_else(|| std::env::var("C2_PYTHON").ok())
        .unwrap_or_else(|| "python3".to_string());
    let output = ProcessCommand::new(&python)
        .args(args)
        .output()
        .map_err(|err| anyhow!("failed to run Python contract command {python:?}: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let detail = if !stderr.trim().is_empty() {
            stderr.trim().to_string()
        } else if !stdout.trim().is_empty() {
            stdout.trim().to_string()
        } else {
            format!("exit status {}", output.status)
        };
        return Err(anyhow!("python contract command failed: {detail}"));
    }
    String::from_utf8(output.stdout)
        .map_err(|err| anyhow!("python contract command emitted non-UTF-8 output: {err}"))
}

fn validate_descriptor_payload(payload: &str) -> Result<()> {
    c2_contract::validate_portable_contract_descriptor_json(payload.as_bytes())
        .map_err(|err| anyhow!("{err}"))
}

fn validate_diagnostic_payload(payload: &str) -> Result<()> {
    let parsed: serde_json::Value = serde_json::from_str(payload)
        .map_err(|err| anyhow!("diagnostic output is not valid JSON: {err}"))?;
    match parsed {
        serde_json::Value::Array(items) if items.iter().all(|item| item.is_object()) => Ok(()),
        serde_json::Value::Array(_) => {
            Err(anyhow!("diagnostic output must be a JSON array of objects"))
        }
        _ => Err(anyhow!("diagnostic output must be a JSON array")),
    }
}

fn write_payload(payload: &str, out: Option<&str>) -> Result<()> {
    if let Some(path) = out {
        std::fs::write(path, payload)
            .map_err(|err| anyhow!("failed to write payload to {path}: {err}"))?;
    } else {
        print!("{payload}");
        if !payload.ends_with('\n') {
            println!();
        }
    }
    Ok(())
}

fn read_payload(path: &str) -> Result<String> {
    if path == "-" {
        return read_descriptor(io::stdin(), "stdin");
    }
    let file = std::fs::File::open(path)
        .map_err(|err| anyhow!("failed to read descriptor from {path}: {err}"))?;
    read_descriptor(file, path)
}

fn read_descriptor(reader: impl Read, source: &str) -> Result<String> {
    let limit = c2_contract::MAX_CONTRACT_SOURCE_BYTES;
    let mut bytes = Vec::new();
    reader
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| anyhow!("failed to read descriptor from {source}: {err}"))?;
    if bytes.len() as u64 > limit {
        return Err(anyhow!(c2_contract::ContractError::LimitExceeded {
            metric: c2_contract::ContractLimitMetric::SourceBytes,
            limit,
            observed: bytes.len() as u64,
            path: "$".to_string(),
        }));
    }
    String::from_utf8(bytes).map_err(|_| {
        anyhow!("failed to read descriptor from {source}: stream did not contain valid UTF-8")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    struct CountingStream<'a> {
        read: &'a Cell<u64>,
    }

    impl Read for CountingStream<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let remaining = c2_contract::MAX_CONTRACT_SOURCE_BYTES + 8192 - self.read.get();
            let len = buf.len().min(8192).min(remaining as usize);
            buf[..len].fill(b' ');
            self.read.set(self.read.get() + len as u64);
            Ok(len)
        }
    }

    #[test]
    fn descriptor_stream_reads_at_most_one_byte_past_source_limit() {
        let read = Cell::new(0);
        let error = read_descriptor(CountingStream { read: &read }, "stdin")
            .unwrap_err()
            .to_string();
        assert_eq!(read.get(), c2_contract::MAX_CONTRACT_SOURCE_BYTES + 1);
        assert!(error.contains("SourceBytes at $: limit=16777216, observed=16777217"));
    }
}
