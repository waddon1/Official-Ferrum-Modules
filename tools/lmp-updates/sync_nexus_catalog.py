#!/usr/bin/env python3
"""Synchronise the LMP Nexus file/update-chain catalogue.

The Nexus API key is read only from NEXUS_API_KEY. No credentials are written
into the generated catalogue or logs.
"""
from __future__ import annotations

import json
import os
import sys
import urllib.error
import urllib.request
from decimal import Decimal, InvalidOperation
from pathlib import Path
from typing import Any

API_ROOT = "https://api.nexusmods.com/v3"
GAME_DOMAIN = "masseffectlegendaryedition"
GAME_SCOPED_MOD_ID = "2009"
SEED_FILE_IDS = ("14807", "14988")
OUTPUT = Path("modules/mass-effect/data/lmp-update-catalog.json")


def api_get(path: str, api_key: str) -> dict[str, Any]:
    request = urllib.request.Request(
        API_ROOT + path,
        headers={
            "apikey": api_key,
            "Accept": "application/json",
            "Application-Name": "Ferrum",
        },
    )
    try:
        with urllib.request.urlopen(request, timeout=30) as response:
            payload = json.loads(response.read().decode("utf-8"))
    except urllib.error.HTTPError as error:
        # Do not include request headers or credentials in diagnostics.
        detail = error.read(2048).decode("utf-8", errors="replace")
        raise RuntimeError(
            f"Nexus API returned HTTP {error.code} for {path}: {detail[:500]}"
        ) from None
    except (urllib.error.URLError, TimeoutError) as error:
        raise RuntimeError(f"Nexus API request failed for {path}: {error}") from None
    if not isinstance(payload, dict) or not isinstance(payload.get("data"), dict):
        raise RuntimeError(f"Nexus API returned an unexpected response for {path}")
    return payload["data"]


def position_key(version: dict[str, Any]) -> Decimal:
    try:
        return Decimal(str(version["position"]))
    except (KeyError, InvalidOperation, ValueError) as error:
        raise RuntimeError("Nexus returned a version without a valid chain position") from error


def compact_version(version: dict[str, Any]) -> dict[str, Any]:
    required = ("id", "game_scoped_id", "name", "version", "position", "category")
    missing = [key for key in required if key not in version]
    if missing:
        raise RuntimeError(f"Nexus version metadata is missing required fields: {', '.join(missing)}")
    file_id = str(version["game_scoped_id"])
    return {
        "version_id": str(version["id"]),
        "file_id": file_id,
        "name": str(version["name"]),
        "version": str(version["version"]),
        "position": str(version["position"]),
        "category": str(version["category"]),
        "uploaded_at": version.get("uploaded_at"),
        "size_in_bytes": version.get("size_in_bytes"),
        "manifest_url": version.get("manifest_url"),
        "security_scan_status": version.get("security_scan_status"),
        "supports_mod_managers": version.get("supports_mod_managers"),
        "is_primary": bool(version.get("is_primary", False)),
        "nexus_url": (
            f"https://www.nexusmods.com/{GAME_DOMAIN}/mods/{GAME_SCOPED_MOD_ID}"
            f"?tab=files&file_id={file_id}"
        ),
    }


def build_catalog(api_key: str) -> dict[str, Any]:
    mod = api_get(f"/games/{GAME_DOMAIN}/mods/{GAME_SCOPED_MOD_ID}", api_key)
    mod_uid = mod.get("id")
    if not mod_uid:
        raise RuntimeError("Nexus did not return the LMP mod's composite ID")

    mod_files = api_get(f"/mods/{mod_uid}/files", api_key).get("mod_files")
    if not isinstance(mod_files, list) or not mod_files:
        raise RuntimeError("Nexus returned no LMP file groups")

    chains: list[dict[str, Any]] = []
    file_locations: dict[str, tuple[str, str]] = {}
    for group in mod_files:
        group_id = str(group.get("id", ""))
        if not group_id:
            raise RuntimeError("Nexus returned a file group without an ID")
        version_data = api_get(f"/mod-files/{group_id}/versions", api_key)
        versions = version_data.get("versions")
        if not isinstance(versions, list):
            raise RuntimeError(f"Nexus returned no version list for file group {group_id}")
        ordered = sorted(versions, key=position_key)
        compact = [compact_version(item) for item in ordered]
        for item in compact:
            file_id = item["file_id"]
            if file_id in file_locations:
                raise RuntimeError(f"Nexus returned duplicate game-scoped file ID {file_id}")
            file_locations[file_id] = (group_id, item["position"])
        chains.append({
            "chain_id": group_id,
            "name": str(group.get("name") or "LMP file group"),
            "is_active": bool(group.get("is_active", False)),
            "versions_count": int(group.get("versions_count") or len(compact)),
            "versions": compact,
        })

    missing_seeds = [file_id for file_id in SEED_FILE_IDS if file_id not in file_locations]
    if missing_seeds:
        raise RuntimeError(
            "The confirmed LMP update seed file IDs were not returned by Nexus: "
            + ", ".join(missing_seeds)
            + ". Refusing to replace the catalogue with incomplete data."
        )

    seed_groups = [file_locations[file_id][0] for file_id in SEED_FILE_IDS]
    seed_positions = [Decimal(file_locations[file_id][1]) for file_id in SEED_FILE_IDS]
    if seed_groups[0] == seed_groups[1] and seed_positions[0] >= seed_positions[1]:
        raise RuntimeError(
            "Nexus chain order conflicts with the confirmed LMP sequence 14807 -> 14988. "
            "Refusing to publish a contradictory update plan."
        )

    chains.sort(key=lambda item: (item["name"].casefold(), item["chain_id"]))
    return {
        "schema_version": 1,
        "source": {
            "provider": "nexus_mods_api_v3",
            "game_domain": GAME_DOMAIN,
            "mod_id": int(GAME_SCOPED_MOD_ID),
            "mod_uid": str(mod_uid),
            "api_chain_metadata": "experimental",
        },
        "seed_sequence": [
            {
                "file_id": file_id,
                "chain_id": seed_groups[index],
                "position": str(file_locations[file_id][1]),
            }
            for index, file_id in enumerate(SEED_FILE_IDS)
        ],
        "seed_policy": (
            "single_nexus_chain"
            if seed_groups[0] == seed_groups[1]
            else "confirmed_seed_order_then_latest_seed_chain"
        ),
        "chains": chains,
    }


def main() -> int:
    api_key = os.environ.get("NEXUS_API_KEY", "").strip()
    if not api_key:
        print(
            "NEXUS_API_KEY is not configured. Add a Nexus Mods API key as the "
            "NEXUS_API_KEY repository Actions secret.",
            file=sys.stderr,
        )
        return 2

    try:
        catalog = build_catalog(api_key)
    except (RuntimeError, json.JSONDecodeError) as error:
        print(f"LMP Nexus catalogue sync failed: {error}", file=sys.stderr)
        return 1

    OUTPUT.parent.mkdir(parents=True, exist_ok=True)
    encoded = json.dumps(catalog, indent=2, ensure_ascii=False) + "\n"
    if OUTPUT.exists() and OUTPUT.read_text(encoding="utf-8") == encoded:
        print("LMP Nexus catalogue is already current; no changes are required.")
        return 0
    OUTPUT.write_text(encoded, encoding="utf-8")
    print(
        f"Updated {OUTPUT} with {len(catalog['chains'])} Nexus file chains "
        f"and {sum(len(chain['versions']) for chain in catalog['chains'])} versions."
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
