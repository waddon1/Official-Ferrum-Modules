import unittest
from decimal import Decimal

from sync_nexus_catalog import position_key, compact_version


class NexusCatalogueTests(unittest.TestCase):
    def test_positions_sort_as_decimal_not_lexically(self):
        versions = [{"position": "10"}, {"position": "2"}, {"position": "1.5"}]
        self.assertEqual(
            [item["position"] for item in sorted(versions, key=position_key)],
            ["1.5", "2", "10"],
        )

    def test_compact_version_preserves_file_identity_and_chain_metadata(self):
        version = compact_version({
            "id": "uuid-version",
            "game_scoped_id": "14807",
            "name": "LMP incremental update",
            "version": "1.0.36",
            "position": "1",
            "category": "update",
            "uploaded_at": "2026-12-01T12:00:00Z",
            "size_in_bytes": 1234,
            "manifest_url": "https://example.invalid/manifest.json",
            "security_scan_status": "clean",
            "supports_mod_managers": False,
            "is_primary": False,
        })
        self.assertEqual(version["file_id"], "14807")
        self.assertEqual(version["position"], "1")
        self.assertEqual(version["category"], "update")
        self.assertTrue(version["nexus_url"].endswith("file_id=14807"))


if __name__ == "__main__":
    unittest.main()
