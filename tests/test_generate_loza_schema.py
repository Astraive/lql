"""Regression tests for scripts/generate_loza_schema.py logical type inference."""
from __future__ import annotations

import importlib.util
import tempfile
import unittest
from pathlib import Path


SCRIPT = Path(__file__).resolve().parents[1] / "scripts" / "generate_loza_schema.py"
_spec = importlib.util.spec_from_file_location("generate_loza_schema", SCRIPT)
generate_loza_schema = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(generate_loza_schema)

_logical_type = generate_loza_schema._logical_type


class LogicalTypeTests(unittest.TestCase):
    def test_one_of_variant_resolving_to_dynamic_is_allowed(self):
        # A nested oneOf with more than one distinct variant resolves to "dynamic".
        # The outer oneOf must accept that variant instead of rejecting it.
        schema = {
            "oneOf": [
                {"type": "string"},
                {"oneOf": [{"type": "integer"}, {"type": "number"}]},
            ]
        }
        self.assertEqual(_logical_type(schema), "dynamic")

    def test_one_of_all_dynamic_variants_is_allowed(self):
        schema = {
            "oneOf": [
                {"oneOf": [{"type": "integer"}, {"type": "number"}]},
                {"oneOf": [{"type": "boolean"}, {"type": "string"}]},
            ]
        }
        self.assertEqual(_logical_type(schema), "dynamic")

    def test_single_variant_still_resolves_directly(self):
        schema = {"oneOf": [{"type": "string"}, {"type": "string"}]}
        self.assertEqual(_logical_type(schema), "string")

    def test_date_time_string_maps_to_timestamp(self):
        schema = {"type": "string", "format": "date-time"}
        self.assertEqual(_logical_type(schema), "timestamp")

    def test_flatten_emits_nested_object_subfields_inside_one_of(self):
        props = {
            "service": {
                "oneOf": [
                    {"type": "string", "minLength": 1},
                    {
                        "type": "object",
                        "required": ["name"],
                        "properties": {
                            "name": {"type": "string", "minLength": 1},
                            "version": {"type": "string"},
                        },
                    },
                ]
            },
            "source": {
                "type": "object",
                "properties": {
                    "sdk": {
                        "oneOf": [
                            {"type": "string"},
                            {
                                "type": "object",
                                "properties": {
                                    "name": {"type": "string"},
                                    "version": {"type": "string"},
                                },
                            },
                        ]
                    }
                },
            },
        }
        flattened = {f["name"]: f for f in generate_loza_schema._flatten(props, {"service"})}
        self.assertEqual(flattened["service"]["field_type"], "dynamic")
        self.assertFalse(flattened["service"]["nullable"])
        self.assertEqual(flattened["service.name"]["field_type"], "string")
        self.assertTrue(flattened["service.name"]["nullable"])
        self.assertEqual(flattened["service.version"]["field_type"], "string")
        self.assertEqual(flattened["source.sdk"]["field_type"], "dynamic")
        self.assertEqual(flattened["source.sdk.name"]["field_type"], "string")
        self.assertEqual(flattened["source.sdk.version"]["field_type"], "string")

    def test_unsupported_one_of_variant_is_still_rejected(self):
        # A variant with no representable type must remain an error.
        schema = {"oneOf": [{"type": "string"}, {}]}
        with self.assertRaises(ValueError):
            _logical_type(schema)
    def test_duplicate_logical_projection_is_rejected(self):
        import json
        import tempfile

        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            schema_dir = root / "schemas" / "json"
            schema_dir.mkdir(parents=True)
            (schema_dir / "event.schema.json").write_text(
                json.dumps({"properties": {"service": {"type": "string"}}}),
                encoding="utf-8",
            )
            defaults = root / "defaults.yaml"
            defaults.write_text(
                "duckdb:\n  schema:\n    first_service: service\n    second_service: service\n",
                encoding="utf-8",
            )
            with self.assertRaisesRegex(ValueError, "first_service.*second_service.*service"):
                generate_loza_schema.generate(root, defaults)

    def test_generation_omits_only_the_collector_internal_user_index(self):
        import json

        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            event = root / "schemas" / "json" / "event.schema.json"
            event.parent.mkdir(parents=True)
            event.write_text(
                json.dumps({"properties": {"service": {"type": "string"}}}),
                encoding="utf-8",
            )
            defaults = root / "defaults.yaml"
            defaults.write_text(
                "duckdb:\n  schema:\n    service: service\n    user_id: user_id\n",
                encoding="utf-8",
            )
            schema = generate_loza_schema.generate(root, defaults)
            fields = schema["sources"]["events"]["fields"]
            self.assertEqual([field["name"] for field in fields], ["service"])
            self.assertEqual(fields[0]["physical"]["column"], "service")
            self.assertEqual(fields[0]["physical"]["storage"], "projection")

            for mapping in ("other: bogus", "other: user_id", "user_id: bogus"):
                defaults.write_text(
                    f"duckdb:\n  schema:\n    {mapping}\n", encoding="utf-8"
                )
                with self.subTest(mapping=mapping), self.assertRaisesRegex(
                    ValueError, "does not map to a canonical event field"
                ):
                    generate_loza_schema.generate(root, defaults)

    def test_bundled_error_paths_stay_raw_without_ignoring_bad_mappings(self):
        import json

        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            event = root / "schemas" / "json" / "event.schema.json"
            event.parent.mkdir(parents=True)
            event.write_text(
                json.dumps(
                    {
                        "properties": {
                            "service": {"type": "string"},
                            "parent_span_id": {"type": "string"},
                            "error": {
                                "type": "object",
                                "properties": {
                                    "stack": {"type": "string"},
                                    "type": {"type": "string"},
                                },
                            },
                        }
                    }
                ),
                encoding="utf-8",
            )
            defaults = root / "defaults.yaml"
            projection_layout = (
                "duckdb:\n  raw_column: payload\n  schema:\n"
                "    service: service\n"
                "    error_stack: error.stack\n    error_type: error.type\n"
            )
            defaults.write_text(projection_layout, encoding="utf-8")
            schema = generate_loza_schema.generate(root, defaults)
            fields = {
                field["name"]: field for field in schema["sources"]["events"]["fields"]
            }
            for path in ("error.stack", "error.type", "parent_span_id"):
                with self.subTest(path=path):
                    self.assertEqual(
                        fields[path]["physical"],
                        {"column": "payload", "source": "events", "storage": "raw"},
                    )
                    self.assertEqual(fields[path]["field_type"], "string")
                    self.assertTrue(fields[path]["nullable"])
            self.assertEqual(
                fields["service"]["physical"],
                {"column": "service", "source": "events", "storage": "projection"},
            )

            defaults.write_text(
                projection_layout + "    duplicate_stack: error.stack\n",
                encoding="utf-8",
            )
            with self.assertRaisesRegex(ValueError, "error_stack.*duplicate_stack.*error.stack"):
                generate_loza_schema.generate(root, defaults)

            defaults.write_text(
                projection_layout.replace("error_stack: error.stack", "error_stack: error.unknown"),
                encoding="utf-8",
            )
            with self.assertRaisesRegex(ValueError, "error_stack.*canonical event field"):
                generate_loza_schema.generate(root, defaults)
    def test_duckdb_must_be_a_mapping(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "defaults.yaml"
            for value in ("null", "[]"):
                path.write_text(f"duckdb: {value}\n", encoding="utf-8")
                with self.subTest(value=value), self.assertRaisesRegex(ValueError, "duckdb must be a mapping"):
                    generate_loza_schema._physical_config(path)

    def test_falsy_non_mapping_root_is_rejected(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "defaults.yaml"
            for value in ("[]", "false", "0", "null", "!!null", '!!null ""', "&a"):
                path.write_text(f"{value}\n", encoding="utf-8")
                with self.subTest(value=value), self.assertRaisesRegex(
                    ValueError, "configuration must be a mapping"
                ):
                    generate_loza_schema._physical_config(path)

    def test_empty_document_uses_defaults(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "defaults.yaml"
            expected = {
                "table": "events",
                "raw": "raw",
                "projections": {},
                "column_types": {},
            }
            for value in ("# no configuration\n", "---", "---\n...\n"):
                path.write_text(value, encoding="utf-8")
                with self.subTest(value=value):
                    self.assertEqual(
                        generate_loza_schema._physical_config(path), expected
                    )

    def test_root_mapping_preserves_configuration(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "defaults.yaml"
            path.write_text(
                "duckdb:\n  table: custom_events\n  raw_column: payload\n",
                encoding="utf-8",
            )
            self.assertEqual(
                generate_loza_schema._physical_config(path),
                {
                    "table": "custom_events",
                    "raw": "payload",
                    "projections": {},
                    "column_types": {},
                },
            )

    def test_collector_internal_user_id_projection_is_skipped(self):
        import json

        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            schema_dir = root / "schemas" / "json"
            schema_dir.mkdir(parents=True)
            (schema_dir / "event.schema.json").write_text(
                json.dumps(
                    {
                        "properties": {
                            "service": {"type": "string"},
                            "parent_span_id": {"type": "string"},
                        }
                    }
                ),
                encoding="utf-8",
            )
            defaults = root / "defaults.yaml"
            defaults.write_text(
                "duckdb:\n  schema:\n    service: service\n    user_id: user_id\n",
                encoding="utf-8",
            )
            generated = generate_loza_schema.generate(root, defaults)
            fields = {f["name"]: f for f in generated["sources"]["events"]["fields"]}
            self.assertIn("parent_span_id", fields)
            self.assertNotIn("user_id", fields)
            self.assertEqual(fields["service"]["physical"]["storage"], "projection")

    def test_unknown_collector_projection_is_still_rejected(self):
        import json

        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            schema_dir = root / "schemas" / "json"
            schema_dir.mkdir(parents=True)
            (schema_dir / "event.schema.json").write_text(
                json.dumps({"properties": {"service": {"type": "string"}}}),
                encoding="utf-8",
            )
            defaults = root / "defaults.yaml"
            defaults.write_text(
                "duckdb:\n  schema:\n    bad_col: nonexistent_field\n",
                encoding="utf-8",
            )
            with self.assertRaisesRegex(
                ValueError, "Collector projection 'bad_col' does not map to a canonical event field"
            ):
                generate_loza_schema.generate(root, defaults)

if __name__ == "__main__":
    unittest.main()
