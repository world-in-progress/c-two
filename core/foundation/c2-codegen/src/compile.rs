use crate::{
    ArtifactComposer, ArtifactKind, ArtifactLimits, ArtifactProvenance, CodegenError,
    ContractArtifact, ContractArtifactSet, fastdb_error,
    targets::{TargetMethod, TargetTopic, render_target_artifacts},
};
use c2_contract::{
    BindingDirection, ContractRelease, ContractReleaseRef, MethodAccess, MethodMode,
    NestedFastDbSpec, canonical_json, lower_hex,
};
use fastdb::{
    ArtifactKind as FastDbArtifactKind, Capabilities, CodegenOptions as FastDbCodegenOptions,
    CodegenTarget as FastDbCodegenTarget, CompiledSpec,
};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ContractCodegenTarget {
    Rust,
    Python,
    TypeScript,
    Java,
}

impl ContractCodegenTarget {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::Python => "python",
            Self::TypeScript => "typescript",
            Self::Java => "java",
        }
    }

    fn fastdb_target(self) -> FastDbCodegenTarget {
        match self {
            Self::Rust => FastDbCodegenTarget::Rust,
            Self::Python => FastDbCodegenTarget::Python,
            Self::TypeScript => FastDbCodegenTarget::TypeScript,
            Self::Java => FastDbCodegenTarget::Java,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContractCodegenOptions {
    pub artifact_limits: ArtifactLimits,
    pub fastdb_codegen: FastDbCodegenOptions,
}

struct BindingFact {
    outer_path: String,
    direction: BindingDirection,
    fastdb_sha256: String,
}

struct PayloadArtifactFact {
    final_path: String,
    core_path: String,
    kind: ArtifactKind,
    sha256: String,
}

struct PayloadFact {
    first_binding_path: String,
    canonical_json: Vec<u8>,
    manifest_json: Vec<u8>,
    capabilities: Capabilities,
    artifacts: Vec<PayloadArtifactFact>,
}

struct MethodFact {
    index: usize,
    name: String,
    access: MethodAccess,
    mode: MethodMode,
    input_sha256: Option<String>,
    output_sha256: Option<String>,
}

struct TopicFact {
    index: usize,
    name: String,
    output_sha256: String,
}

pub fn compile_contract_artifacts(
    release: &ContractRelease,
    target: ContractCodegenTarget,
    options: &ContractCodegenOptions,
) -> Result<ContractArtifactSet, CodegenError> {
    let descriptor = release.descriptor();
    let release_ref = release.reference();
    let release_ref_json = release_ref.to_canonical_json()?;
    let mut bindings = Vec::new();
    let mut methods = Vec::new();
    let mut topics = Vec::new();
    let mut compiled_digests = BTreeMap::new();
    let mut payloads = BTreeMap::<String, PayloadFact>::new();
    let mut payload_artifacts = Vec::new();

    for (index, method) in descriptor.methods().iter().enumerate() {
        let input_sha256 = method
            .input()
            .map(|nested| {
                compile_binding(
                    nested,
                    target,
                    options,
                    &mut compiled_digests,
                    &mut payloads,
                    &mut payload_artifacts,
                )
            })
            .transpose()?;
        if let (Some(nested), Some(digest)) = (method.input(), input_sha256.as_ref()) {
            bindings.push(BindingFact {
                outer_path: nested.outer_path().to_string(),
                direction: nested.direction(),
                fastdb_sha256: digest.clone(),
            });
        }

        let output_sha256 = method
            .output()
            .map(|nested| {
                compile_binding(
                    nested,
                    target,
                    options,
                    &mut compiled_digests,
                    &mut payloads,
                    &mut payload_artifacts,
                )
            })
            .transpose()?;
        if let (Some(nested), Some(digest)) = (method.output(), output_sha256.as_ref()) {
            bindings.push(BindingFact {
                outer_path: nested.outer_path().to_string(),
                direction: nested.direction(),
                fastdb_sha256: digest.clone(),
            });
        }
        methods.push(MethodFact {
            index,
            name: method.name().to_string(),
            access: method.access(),
            mode: method.mode(),
            input_sha256,
            output_sha256,
        });
    }

    let target_methods = methods
        .iter()
        .map(|method| TargetMethod {
            index: method.index,
            name: &method.name,
            access: method.access,
            mode: method.mode,
            input_sha256: method.input_sha256.as_deref(),
            output_sha256: method.output_sha256.as_deref(),
        })
        .collect::<Vec<_>>();
    // Topic outputs share the digest-deduplicated payload composition with
    // method bindings, so equal FastDB specifications compile to one subtree.
    for (index, topic) in descriptor.topics().iter().enumerate() {
        let output_sha256 = compile_binding(
            topic.output(),
            target,
            options,
            &mut compiled_digests,
            &mut payloads,
            &mut payload_artifacts,
        )?;
        bindings.push(BindingFact {
            outer_path: topic.output().outer_path().to_string(),
            direction: BindingDirection::Output,
            fastdb_sha256: output_sha256.clone(),
        });
        topics.push(TopicFact {
            index,
            name: topic.name().to_string(),
            output_sha256,
        });
    }
    let target_topics = topics
        .iter()
        .map(|topic| TargetTopic {
            index: topic.index,
            name: &topic.name,
            output_sha256: topic.output_sha256.as_str(),
        })
        .collect::<Vec<_>>();
    let target_artifacts =
        render_target_artifacts(target, descriptor, &target_methods, &target_topics)?;
    let contract_artifact = ContractArtifact::new(
        "metadata/contract.json",
        ArtifactKind::Metadata,
        descriptor.canonical_json().as_bytes().to_vec(),
        ArtifactProvenance::new("c-two", "contract-release")?,
    )?;
    let release_ref_artifact = ContractArtifact::new(
        "metadata/contract-release-ref.json",
        ArtifactKind::Metadata,
        release_ref_json.as_bytes().to_vec(),
        ArtifactProvenance::new("c-two", "contract-release-ref")?,
    )?;
    let manifest_bytes = composition_manifest(target, &release_ref, &bindings, &payloads)?;
    let manifest_artifact = ContractArtifact::new(
        "metadata/composition-manifest.json",
        ArtifactKind::Metadata,
        manifest_bytes,
        ArtifactProvenance::new("c-two", "artifact-composition")?,
    )?;

    let mut composer = ArtifactComposer::new(options.artifact_limits);
    composer.push(contract_artifact);
    composer.push(release_ref_artifact);
    composer.extend(target_artifacts);
    composer.extend(payload_artifacts);
    composer.push(manifest_artifact);
    composer.finish()
}

fn compile_binding<'a>(
    nested: &'a NestedFastDbSpec,
    target: ContractCodegenTarget,
    options: &ContractCodegenOptions,
    compiled_digests: &mut BTreeMap<&'a str, String>,
    payloads: &mut BTreeMap<String, PayloadFact>,
    payload_artifacts: &mut Vec<ContractArtifact>,
) -> Result<String, CodegenError> {
    let json = nested.canonical_json();
    if let Some(digest) = compiled_digests.get(json) {
        return Ok(digest.clone());
    }
    let compiled = compile_nested(nested)?;
    let digest = compiled
        .sha256()
        .map_err(|error| fastdb_error(nested.outer_path(), error))?;
    let digest_hex = lower_hex(&digest);
    let canonical_json = compiled
        .canonical_json()
        .map_err(|error| fastdb_error(nested.outer_path(), error))?;
    let calculated: [u8; 32] = Sha256::digest(&canonical_json).into();
    if calculated != digest {
        return Err(CodegenError::FastDbCanonicalDigestMismatch {
            binding_path: nested.outer_path().to_string(),
            expected: digest_hex,
            actual: lower_hex(&calculated),
        });
    }
    let manifest_json = compiled
        .manifest_json()
        .map_err(|error| fastdb_error(nested.outer_path(), error))?;
    let capabilities = compiled
        .capabilities()
        .map_err(|error| fastdb_error(nested.outer_path(), error))?;

    if let Some(existing) = payloads.get(&digest_hex) {
        if existing.canonical_json != canonical_json
            || existing.manifest_json != manifest_json
            || existing.capabilities != capabilities
        {
            return Err(CodegenError::FastDbIdentityConflict {
                sha256: digest_hex,
                first_binding_path: existing.first_binding_path.clone(),
                second_binding_path: nested.outer_path().to_string(),
            });
        }
        compiled_digests.insert(json, digest_hex.clone());
        return Ok(digest_hex);
    }

    let generated = compiled
        .generate(target.fastdb_target(), &options.fastdb_codegen)
        .map_err(|error| fastdb_error(nested.outer_path(), error))?;
    let count = generated
        .len()
        .map_err(|error| fastdb_error(nested.outer_path(), error))?;
    let mut artifact_facts = Vec::new();
    for index in 0..count {
        let artifact = generated
            .artifact(index)
            .map_err(|error| fastdb_error(nested.outer_path(), error))?;
        let kind = match artifact.kind {
            FastDbArtifactKind::Source => ArtifactKind::Source,
        };
        let final_path = if target == ContractCodegenTarget::Java {
            format!("java/src/main/java/{}", artifact.relative_path)
        } else {
            format!(
                "{}/payloads/{}/{}",
                target.as_str(),
                digest_hex,
                artifact.relative_path
            )
        };
        let provenance = ArtifactProvenance::new(
            "fastdb-core",
            format!("{}#{digest_hex}", nested.outer_path()),
        )?;
        let composed = ContractArtifact::from_claimed_parts(
            final_path.clone(),
            kind,
            artifact.bytes,
            artifact.sha256,
            provenance,
        )?;
        artifact_facts.push(PayloadArtifactFact {
            final_path,
            core_path: artifact.relative_path,
            kind,
            sha256: composed.sha256_hex(),
        });
        payload_artifacts.push(composed);
    }
    artifact_facts.sort_unstable_by(|left, right| left.final_path.cmp(&right.final_path));
    payloads.insert(
        digest_hex.clone(),
        PayloadFact {
            first_binding_path: nested.outer_path().to_string(),
            canonical_json,
            manifest_json,
            capabilities,
            artifacts: artifact_facts,
        },
    );
    compiled_digests.insert(json, digest_hex.clone());
    Ok(digest_hex)
}

fn compile_nested(nested: &NestedFastDbSpec) -> Result<CompiledSpec, CodegenError> {
    CompiledSpec::compile(nested.canonical_json().as_bytes())
        .map_err(|error| fastdb_error(nested.outer_path(), error))
}

#[derive(Serialize)]
struct CompositionManifest<'a> {
    schema: &'static str,
    target: &'static str,
    contract_release: &'a ContractReleaseRef,
    bindings: Vec<ManifestBinding<'a>>,
    payloads: Vec<ManifestPayload<'a>>,
}

#[derive(Serialize)]
struct ManifestBinding<'a> {
    outer_path: &'a str,
    direction: &'static str,
    fastdb_sha256: &'a str,
}

#[derive(Serialize)]
struct ManifestPayload<'a> {
    fastdb_sha256: &'a str,
    canonical_spec: Value,
    manifest: Value,
    capabilities: ManifestCapabilities,
    artifacts: Vec<ManifestArtifact<'a>>,
}

#[derive(Serialize)]
struct ManifestCapabilities {
    semantic_flags: u64,
    operation_flags: u64,
    codegen_target_flags: u64,
    direct_build_status: u32,
}

#[derive(Serialize)]
struct ManifestArtifact<'a> {
    path: &'a str,
    core_path: &'a str,
    kind: &'static str,
    sha256: &'a str,
}

fn composition_manifest(
    target: ContractCodegenTarget,
    release_ref: &ContractReleaseRef,
    bindings: &[BindingFact],
    payloads: &BTreeMap<String, PayloadFact>,
) -> Result<Vec<u8>, CodegenError> {
    let bindings = bindings
        .iter()
        .map(|binding| ManifestBinding {
            outer_path: &binding.outer_path,
            direction: direction_name(binding.direction),
            fastdb_sha256: &binding.fastdb_sha256,
        })
        .collect();
    let payloads = payloads
        .iter()
        .map(|(sha256, payload)| {
            let parse = |bytes: &[u8], fact| {
                serde_json::from_slice(bytes).map_err(|error| CodegenError::FastDbInvalidJson {
                    binding_path: payload.first_binding_path.clone(),
                    fact,
                    message: error.to_string(),
                })
            };
            let caps = payload.capabilities;
            Ok(ManifestPayload {
                fastdb_sha256: sha256,
                canonical_spec: parse(&payload.canonical_json, "canonical specification")?,
                manifest: parse(&payload.manifest_json, "manifest")?,
                capabilities: ManifestCapabilities {
                    semantic_flags: caps.semantic_flags,
                    operation_flags: caps.operation_flags,
                    codegen_target_flags: caps.codegen_target_flags,
                    direct_build_status: caps.direct_build_status,
                },
                artifacts: payload
                    .artifacts
                    .iter()
                    .map(|artifact| ManifestArtifact {
                        path: &artifact.final_path,
                        core_path: &artifact.core_path,
                        kind: artifact.kind.as_str(),
                        sha256: &artifact.sha256,
                    })
                    .collect(),
            })
        })
        .collect::<Result<_, CodegenError>>()?;
    let manifest = CompositionManifest {
        schema: "c-two.artifact-composition.v1",
        target: target.as_str(),
        contract_release: release_ref,
        bindings,
        payloads,
    };
    let value = serde_json::to_value(manifest)
        .map_err(|error| CodegenError::MetadataSerialization(error.to_string()))?;
    Ok(canonical_json(&value).into_bytes())
}

fn direction_name(direction: BindingDirection) -> &'static str {
    match direction {
        BindingDirection::Input => "input",
        BindingDirection::Output => "output",
    }
}
