from pathlib import Path
import runpy
import tempfile
import unittest


checker = runpy.run_path(str(Path(__file__).resolve().parents[2] / "dev/i18n.py"))


class CatalogChecks(unittest.TestCase):
    def errors(self, code, path="views.rs"):
        messages = {"view.open": "Open {file}", "view.close": "Close"}
        return list(checker["source_errors"](code, Path(path), messages))

    def test_checks_widgets_and_formatted_text(self):
        for code in [
            'button("open-file", "Open file", t)',
            'Tooltip::new("Open file")',
            '.child(format!("Opening {file}"))',
            '.set_placeholder(\n "File name", cx)',
        ]:
            with self.subTest(code=code):
                self.assertTrue(self.errors(code))

    def test_ignores_ids_sql_and_test_code(self):
        code = """
        button("open-file", crate::i18n::t("view.close"), t);
        let sql = "DROP TABLE example";
        // .child("Not a button")
        """
        self.assertFalse(self.errors(code))
        self.assertFalse(self.errors('.child("Fixture")', "e2e.rs"))

    def test_checks_arguments_including_nested_calls(self):
        code = 'i18n::tf("view.open", &[("file", &i18n::t("view.close"))])'
        self.assertFalse(self.errors(code))
        self.assertTrue(self.errors(code.replace('"file"', '"path"')))
        self.assertTrue(self.errors('i18n::t("view.open")'))
        self.assertTrue(self.errors('i18n::t("view.missing")'))

    def test_generated_sql_and_agent_data_are_locale_independent(self):
        for path, name in checker["STABLE_OUTPUT"].items():
            with self.subTest(path=path):
                code = f'fn {name}() {{\n    crate::i18n::t("view.close")\n}}'
                self.assertTrue(self.errors(code, path))
                self.assertFalse(self.errors(code.replace('crate::i18n::t("view.close")', 'value'), path))

    def test_checks_indirect_keys(self):
        self.assertTrue(self.errors('let key = "boards.table.rows_range";'))

    def test_checks_shortcut_keys(self):
        code = 'registry! {\n ("open", "Open", None, [], Open),\n}'
        self.assertTrue(self.errors(code, "keybindings.rs"))

    def test_rejects_duplicate_and_malformed_messages(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "en.json"
            for text in ['{"x":"A","x":"B"}', '{"x":"{name"}', '{"x":" "}']:
                path.write_text(text, encoding="utf-8")
                with self.assertRaises(ValueError):
                    checker["read"](path)
