use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;

const CATALOG_URL: &str = "https://raw.githubusercontent.com/waddon1/Official-Ferrum-Modules/Mass-Effect-Module/modules/mass-effect/data/lmp-update-catalog.json";

#[derive(Debug, Clone, Deserialize)]
struct Catalog {
    schema_version: u32,
    #[serde(default)]
    seed_sequence: Vec<SeedVersion>,
    #[serde(default)]
    chains: Vec<UpdateChain>,
}

#[derive(Debug, Clone, Deserialize)]
struct SeedVersion {
    file_id: String,
    chain_id: Option<String>,
    position: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct UpdateChain {
    chain_id: String,
    name: String,
    #[serde(default)]
    versions: Vec<UpdateVersion>,
}

#[derive(Debug, Clone, Deserialize)]
struct UpdateVersion {
    file_id: String,
    name: String,
    version: String,
    position: String,
    category: String,
    nexus_url: String,
    #[serde(default)]
    size_in_bytes: Option<u64>,
}

impl UpdateVersion {
    fn numeric_position(&self) -> Result<f64, String> {
        let value = self.position.parse::<f64>()
            .map_err(|_| format!("Nexus returned an invalid chain position for file {}", self.file_id))?;
        if !value.is_finite() {
            return Err(format!("Nexus returned a non-finite chain position for file {}", self.file_id));
        }
        Ok(value)
    }

    fn is_available(&self) -> bool {
        !matches!(self.category.to_ascii_lowercase().as_str(), "archived" | "removed")
    }

    fn is_incremental_update(&self) -> bool {
        self.category.eq_ignore_ascii_case("update")
    }
}

fn ordered_versions(chain: &UpdateChain) -> Result<Vec<&UpdateVersion>, String> {
    let mut versions: Vec<_> = chain.versions.iter().collect();
    for version in &versions {
        version.numeric_position()?;
    }
    versions.sort_by(|left, right| {
        left.numeric_position().unwrap_or_default()
            .total_cmp(&right.numeric_position().unwrap_or_default())
    });
    if versions.windows(2).any(|pair| {
        pair[0].numeric_position().ok() == pair[1].numeric_position().ok()
    }) {
        return Err(format!("Nexus returned duplicate positions in update chain '{}'.", chain.name));
    }
    Ok(versions)
}

fn find_installed<'a>(
    chain: &'a UpdateChain,
    installed_version: &str,
) -> Result<&'a UpdateVersion, String> {
    let matches: Vec<_> = chain.versions.iter()
        .filter(|version| version.version.trim() == installed_version.trim())
        .collect();
    match matches.as_slice() {
        [version] => Ok(version),
        [] => Err(format!(
            "Installed LMP version {installed_version} is not present in the Nexus update chain '{}'. Ferrum will not guess a starting point; install the supported full LMP release or check the installation metadata.",
            chain.name
        )),
        _ => Err(format!(
            "Installed LMP version {installed_version} appears more than once in the Nexus update chain '{}'. The update path is ambiguous, so no steps were generated.",
            chain.name
        )),
    }
}

fn append_after<'a>(
    output: &mut Vec<&'a UpdateVersion>,
    chain: &'a UpdateChain,
    position: f64,
) -> Result<(), String> {
    for version in ordered_versions(chain)? {
        if version.numeric_position()? > position {
            if !version.is_available() {
                return Err(format!(
                    "The next LMP update ({}, file {}) is archived or removed on Nexus. Ferrum stopped rather than skipping a required chain step.",
                    version.version, version.file_id
                ));
            }
            if !version.is_incremental_update() {
                return Err(format!(
                    "Nexus categorises file {} ({}) as '{}', not an incremental update. Ferrum will not treat a full or optional package as a patch.",
                    version.file_id, version.version, version.category
                ));
            }
            output.push(version);
        }
    }
    Ok(())
}

/// Fetch the generated, credential-free catalogue and plan every required step
/// after the locally detected LMP version. Downloads remain user-initiated.
pub fn check_updates(installed_version: &str) -> Result<Value, String> {
    if installed_version.trim().is_empty() {
        return Err("Ferrum could not read the installed LMP release version.".into());
    }

    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(25))
        .user_agent(concat!("Ferrum-Mass-Effect/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|error| format!("Could not initialise the Nexus catalogue client: {error}"))?;
    let response = client.get(CATALOG_URL).send()
        .map_err(|error| format!("Could not retrieve the LMP update catalogue: {error}"))?;
    if !response.status().is_success() {
        return Err(format!("The LMP update catalogue returned HTTP {}.", response.status()));
    }
    let catalog: Catalog = response.json()
        .map_err(|error| format!("The LMP update catalogue is invalid or out of date: {error}"))?;
    if catalog.schema_version != 1 {
        return Err(format!("Unsupported LMP update catalogue schema {}.", catalog.schema_version));
    }

    if catalog.seed_sequence.len() != 2
        || catalog.seed_sequence[0].file_id != "14807"
        || catalog.seed_sequence[1].file_id != "14988"
    {
        return Err("The LMP update catalogue does not contain the confirmed starting sequence 14807 -> 14988.".into());
    }

    let first_seed = catalog.seed_sequence.first().ok_or("The LMP update catalogue has no starting file")?;
    let second_seed = catalog.seed_sequence.get(1).ok_or("The LMP update catalogue has no second starting file")?;
    let first_chain_id = first_seed.chain_id.as_deref().ok_or("Nexus chain metadata for file 14807 is not available yet")?;
    let second_chain_id = second_seed.chain_id.as_deref().ok_or("Nexus chain metadata for file 14988 is not available yet")?;
    let first_chain = catalog.chains.iter().find(|chain| chain.chain_id == first_chain_id)
        .ok_or("The Nexus chain containing file 14807 is missing from the catalogue")?;
    let second_chain = catalog.chains.iter().find(|chain| chain.chain_id == second_chain_id)
        .ok_or("The Nexus chain containing file 14988 is missing from the catalogue")?;

    let mut steps: Vec<&UpdateVersion> = Vec::new();
    if first_chain_id == second_chain_id {
        let installed = find_installed(first_chain, installed_version)?;
        append_after(&mut steps, first_chain, installed.numeric_position()?)?;
    } else {
        let first_matches: Vec<_> = first_chain.versions.iter()
            .filter(|version| version.version.trim() == installed_version.trim()).collect();
        let second_matches: Vec<_> = second_chain.versions.iter()
            .filter(|version| version.version.trim() == installed_version.trim()).collect();
        if first_matches.len() + second_matches.len() > 1 {
            return Err(format!("Installed LMP version {installed_version} appears more than once across the confirmed Nexus chains. The update path is ambiguous."));
        }
        if let Some(installed) = first_matches.first() {
            append_after(&mut steps, first_chain, installed.numeric_position()?)?;
            let seed_position = second_seed.position.as_deref()
                .ok_or("Nexus did not provide the position for file 14988")?
                .parse::<f64>().map_err(|_| "Nexus returned an invalid position for file 14988")?;
            for version in ordered_versions(second_chain)? {
                if version.numeric_position()? >= seed_position {
                    if !version.is_available() {
                        return Err(format!("The next LMP update ({}, file {}) is unavailable on Nexus.", version.version, version.file_id));
                    }
                    if !version.is_incremental_update() {
                        return Err(format!("Nexus categorises file {} ({}) as '{}', not an incremental update.", version.file_id, version.version, version.category));
                    }
                    steps.push(version);
                }
            }
        } else if let Some(installed) = second_matches.first() {
            append_after(&mut steps, second_chain, installed.numeric_position()?)?;
        } else {
            return Err(format!(
                "Installed LMP version {installed_version} is not present in either confirmed Nexus update chain. Ferrum will not guess an update path."
            ));
        }
    }

    let mut seen = std::collections::BTreeSet::new();
    steps.retain(|version| seen.insert(version.file_id.clone()));
    let step_values: Vec<Value> = steps.iter().enumerate().map(|(index, version)| json!({
        "step": index + 1,
        "file_id": version.file_id,
        "name": version.name,
        "version": version.version,
        "position": version.position,
        "category": version.category,
        "size_in_bytes": version.size_in_bytes,
        "nexus_url": version.nexus_url,
        "requires_manual_download": true
    })).collect();

    let status = if steps.is_empty() { "up_to_date" } else { "update_available" };
    let message = if steps.is_empty() {
        format!("LMP is already at the latest version in the confirmed Nexus update chain ({installed_version}).")
    } else {
        let mut lines = vec![format!("{} incremental update step(s) are available after LMP {installed_version}. Download and install them in this exact order:", steps.len())];
        for (index, version) in steps.iter().enumerate() {
            lines.push(format!("{}. LMP {} (Nexus file {}): {}", index + 1, version.version, version.file_id, version.nexus_url));
        }
        lines.join("\n")
    };

    Ok(json!({
        "status": status,
        "installed_version": installed_version,
        "target_version": steps.last().map(|version| version.version.as_str()).unwrap_or(installed_version),
        "steps": step_values,
        "message": message,
        "explanation": "The sequence is derived from Nexus file-chain identity and position metadata. Ferrum lists the download pages but does not download or install archives automatically."
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version(file_id: &str, version: &str, position: &str) -> UpdateVersion {
        UpdateVersion {
            file_id: file_id.into(),
            name: format!("LMP {version}"),
            version: version.into(),
            position: position.into(),
            category: "update".into(),
            nexus_url: format!("https://www.nexusmods.com/masseffectlegendaryedition/mods/2009?tab=files&file_id={file_id}"),
            size_in_bytes: None,
        }
    }

    #[test]
    fn orders_updates_by_nexus_position_not_file_id() {
        let chain = UpdateChain {
            chain_id: "chain-a".into(),
            name: "LMP updates".into(),
            versions: vec![
                version("14988", "1.1", "2"),
                version("14807", "1.0.36", "1"),
                version("15000", "1.2", "3"),
            ],
        };
        let installed = find_installed(&chain, "1.0.36").unwrap();
        let mut steps = Vec::new();
        append_after(&mut steps, &chain, installed.numeric_position().unwrap()).unwrap();
        assert_eq!(steps.iter().map(|item| item.file_id.as_str()).collect::<Vec<_>>(), vec!["14988", "15000"]);
    }

    #[test]
    fn rejects_unknown_installed_version_instead_of_guessing() {
        let chain = UpdateChain {
            chain_id: "chain-a".into(),
            name: "LMP updates".into(),
            versions: vec![version("14807", "1.0.36", "1")],
        };
        assert!(find_installed(&chain, "1.0.35").unwrap_err().contains("will not guess"));
    }

    #[test]
    fn rejects_unavailable_required_chain_step() {
        let mut next = version("14988", "1.1", "2");
        next.category = "archived".into();
        let chain = UpdateChain {
            chain_id: "chain-a".into(),
            name: "LMP updates".into(),
            versions: vec![version("14807", "1.0.36", "1"), next],
        };
        let mut steps = Vec::new();
        let error = append_after(&mut steps, &chain, 1.0).unwrap_err();
        assert!(error.contains("archived or removed"));
    }
}
