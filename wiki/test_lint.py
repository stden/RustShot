"""Focused tests for the dependency-free retrieval-corpus validator."""

from __future__ import annotations

import contextlib
import io
import tempfile
import unittest
from pathlib import Path
from unittest import mock

from wiki import lint as rag_lint


class KnowledgeValidatorTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temporary_directory = tempfile.TemporaryDirectory()
        self.root = Path(self.temporary_directory.name).resolve()
        self.wiki_root = self.root / "wiki"
        self.pages_root = self.wiki_root / "pages"
        self.pages_root.mkdir(parents=True)
        (self.root / "src").mkdir()
        (self.root / "src" / "lib.rs").write_text("// canonical source\n", encoding="utf-8")
        self.index_path = self.wiki_root / "index.md"
        self.index_path.write_text("[Example](pages/example.md)\n", encoding="utf-8")
        self.constants = mock.patch.multiple(
            rag_lint,
            REPO_ROOT=self.root,
            WIKI_ROOT=self.wiki_root,
            PAGES_ROOT=self.pages_root,
            INDEX_PATH=self.index_path,
        )
        self.constants.start()

    def tearDown(self) -> None:
        self.constants.stop()
        self.temporary_directory.cleanup()

    def write_page(
        self,
        *,
        include_summary: bool = True,
        source_path: str = "src/lib.rs",
        body_suffix: str = "",
    ) -> Path:
        metadata = [
            "---",
            "id: concept.example",
            "kind: concept",
            "title: Example",
        ]
        if include_summary:
            metadata.append(
                "summary: Explains enough project-specific detail to form a valid retrieval summary."
            )
        metadata.extend(
            [
                "tags:",
                "  - example",
                "  - retrieval",
                "source_paths:",
                f"  - {source_path}",
                "related:",
                "  - concept.example",
                "---",
                "# Example",
                "",
                "Valid body.",
            ]
        )
        if body_suffix:
            metadata.extend(["", body_suffix])
        page = self.pages_root / "example.md"
        page.write_text("\n".join(metadata) + "\n", encoding="utf-8")
        return page

    def test_invalid_metadata_is_reported(self) -> None:
        page = self.write_page(include_summary=False)
        errors: list[str] = []

        rag_lint.validate_page(page, errors)

        self.assertTrue(any("missing fields: summary" in error for error in errors))

    def test_broken_local_link_is_reported(self) -> None:
        page = self.write_page(body_suffix="[Missing](missing.md)")
        errors: list[str] = []

        rag_lint.validate_page(page, errors)

        self.assertTrue(any("local Markdown link does not exist" in error for error in errors))

    def test_missing_source_path_is_reported(self) -> None:
        page = self.write_page(source_path="src/missing.rs")
        errors: list[str] = []

        rag_lint.validate_page(page, errors)

        self.assertTrue(any("source path does not name a file" in error for error in errors))

    def test_diagnostics_are_deterministic_and_main_fails(self) -> None:
        self.write_page(source_path="src/missing.rs", body_suffix="[Missing](missing.md)")

        first = rag_lint.validate()
        second = rag_lint.validate()

        self.assertEqual(first, second)
        with mock.patch.object(rag_lint, "validate", return_value=first):
            output = io.StringIO()
            with contextlib.redirect_stdout(output):
                exit_code = rag_lint.main()
        self.assertEqual(exit_code, 1)
        self.assertIn("RAG knowledge-base validation failed", output.getvalue())

    def write_custom_page(
        self,
        filename: str = "example.md",
        *,
        page_id: str = "concept.example",
        kind: str = "concept",
        title: str | None = "Example",
        summary: str = "Explains enough project-specific detail to form a valid retrieval summary.",
        tags: tuple[str, ...] = ("example", "retrieval"),
        source_paths: tuple[str, ...] = ("src/lib.rs",),
        related: tuple[str, ...] = ("concept.example",),
        extra_fields: tuple[str, ...] = (),
        heading: str | None = None,
        body: str = "Valid body.",
    ) -> Path:
        lines = [
            "---",
            f"id: {page_id}",
            f"kind: {kind}",
            *([f"title: {title}"] if title is not None else []),
            f"summary: {summary}",
            *extra_fields,
            "tags:",
            *(f"  - {tag}" for tag in tags),
            "source_paths:",
            *(f"  - {src}" for src in source_paths),
            "related:",
            *(f"  - {rel}" for rel in related),
            "---",
            heading if heading is not None else f"# {title or 'Example'}",
            "",
            body,
        ]
        page = self.pages_root / filename
        page.write_text("\n".join(lines) + "\n", encoding="utf-8")
        return page

    def test_parse_front_matter_rejects_malformed_inputs(self) -> None:
        cases = [
            ("empty.md", "plain text\n", "must start with YAML front matter"),
            ("unclosed.md", "---\nid: concept.a\n", "no closing '---'"),
            ("orphan_item.md", "---\n  - orphan\n---\n", "list item has no field"),
            ("empty_item.md", "---\ntags:\n  -    \n---\n", "list item is empty"),
            ("bad_syntax.md", "---\nnot valid syntax\n---\n", "unsupported front matter syntax"),
            ("dup_key.md", "---\nid: concept.a\nid: concept.b\n---\n", "duplicate field 'id'"),
            ("inline_list.md", "---\ntags: inline\n---\n", "must use a bullet list"),
            ("empty_scalar.md", "---\ntitle:\n---\n", "must have a value"),
        ]
        for filename, content, expected_msg in cases:
            with self.subTest(filename=filename):
                path = self.pages_root / filename
                path.write_text(content, encoding="utf-8")
                with self.assertRaisesRegex(ValueError, expected_msg):
                    rag_lint.parse_front_matter(path)

    def test_validate_page_reports_field_and_link_errors(self) -> None:
        unparsable = self.pages_root / "unparsable.md"
        unparsable.write_text("no front matter\n", encoding="utf-8")
        errs: list[str] = []
        self.assertIsNone(rag_lint.validate_page(unparsable, errs))
        self.assertTrue(any("must start with YAML front matter" in e for e in errs))

        bad_page = self.write_custom_page(
            "bad.md",
            page_id="entity.example",
            kind="invalid",
            title="Valid Title",
            summary="too short",
            tags=("OnlyOne_Invalid",),
            source_paths=("src/lib.rs", "src/lib.rs", "../outside.rs", "wiki/index.md"),
            related=("concept.example", "concept.example"),
            extra_fields=("extra_field: surprise",),
            heading="# Wrong Heading",
            body="Links: [Anchor](#sec) [Web](https://example.com) [Escapes](../../../outside.md)",
        )
        errors: list[str] = []
        rag_lint.validate_page(bad_page, errors)
        joined = "\n".join(errors)
        for fragment in (
            "unknown fields: extra_field",
            "'kind' must be concept, entity, or source",
            "id prefix must match kind",
            "first heading must be '# Valid Title'",
            "'summary' must contain 40 to 240 characters",
            "'tags' must contain at least two entries",
            "source paths must be unique",
            "source path escapes the repository",
            "source path must point outside the retrieval corpus",
            "related ids must be unique",
            "local Markdown link escapes the repository",
        ):
            self.assertIn(fragment, joined)

        bad_tags_and_empty_lists = self.write_custom_page(
            "bad2.md",
            page_id="BAD_ID",
            kind="concept",
            title=None,
            summary="x" * 241,
            tags=("dup", "dup"),
            source_paths=(),
            related=(),
            heading="No heading",
        )
        errors2: list[str] = []
        rag_lint.validate_page(bad_tags_and_empty_lists, errors2)
        joined2 = "\n".join(errors2)
        for fragment in (
            "'id' must be a stable kind.slug identifier",
            "'title' must be non-empty",
            "tags must be unique lowercase slugs",
            "'source_paths' must not be empty",
            "'related' must not be empty",
        ):
            self.assertIn(fragment, joined2)

        # Also exercise non-repository target link formatting branch
        outside = self.pages_root / "outside_link.md"
        outside.write_text(
            "---\nid: concept.outside\nkind: concept\ntitle: Outside\n"
            "summary: Explains enough project-specific detail to form a valid retrieval summary.\n"
            "tags:\n  - a\n  - b\nsource_paths:\n  - src/lib.rs\nrelated:\n  - concept.outside\n---\n"
            "# Outside\n\n[Rel](sub/missing.md)\n",
            encoding="utf-8",
        )
        outside_errs: list[str] = []
        rag_lint.validate_page(outside, outside_errs)
        self.assertTrue(any("wiki/pages/sub/missing.md" in e for e in outside_errs))

    def test_validate_index_corpus_cross_checks_and_main_success(self) -> None:
        # Empty corpus branch
        self.assertIn("retrieval corpus is empty", "\n".join(rag_lint.validate()))

        # Valid single-page corpus succeeds cleanly and main() returns 0
        self.write_custom_page("example.md")
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            code = rag_lint.main()
        self.assertEqual(code, 0)
        self.assertIn("RAG knowledge base is valid: 1 indexed pages", output.getvalue())

        # Duplicate id, unknown related id, duplicate index link, unindexed page, missing index target
        self.write_custom_page(
            "second.md",
            page_id="concept.example",
            related=("concept.missing",),
        )
        self.index_path.write_text(
            "[Ex1](pages/example.md)\n[Ex2](pages/example.md)\n[Ghost](pages/ghost.md)\n",
            encoding="utf-8",
        )
        joined = "\n".join(rag_lint.validate())
        for fragment in (
            "duplicate page links: pages/example.md",
            "unindexed pages: pages/second.md",
            "links to missing pages: pages/ghost.md",
            "duplicate id 'concept.example'",
            "related id does not exist: concept.missing",
        ):
            self.assertIn(fragment, joined)


if __name__ == "__main__":
    unittest.main()
