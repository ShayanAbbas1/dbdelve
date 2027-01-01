"""Check embedded UI catalogs and report untranslated keys. No Rust build needed."""

import argparse
import json
import re
import sys
from collections import Counter
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
LOCALES = ROOT / "locales"
PLACEHOLDER = re.compile(r"\{[a-zA-Z_][a-zA-Z_0-9]*\}")


def unique(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError(f"duplicate key {key!r}")
        result[key] = value
    return result


def read(path):
    catalog = json.loads(path.read_text(encoding="utf-8"), object_pairs_hook=unique)
    if not isinstance(catalog, dict) or not catalog:
        raise ValueError("expected a non-empty JSON object")
    for key, value in catalog.items():
        if not key.strip() or not isinstance(value, str) or not value.strip():
            raise ValueError(f"{key!r}: keys and messages must be non-empty strings")
        plain = PLACEHOLDER.sub("", value)
        if "{" in plain or "}" in plain:
            raise ValueError(f"{key}: malformed placeholder")
    return catalog


# Check the first text argument at common display boundaries. Restrict the
# scan to these positions so SQL, command IDs and stored values stay literal.
DISPLAY = re.compile(
    r'\b(?:(?:child|label|tooltip|tooltip_with_action|placeholder|set_placeholder|'
    r'accessibility_label|Tooltip::new|PopupMenuItem::new|MenuItem::action|'
    r'note|set_title|hint|set_hint|set_tooltip|set_message|'
    r'submenu|set_description|set_empty_state)\s*\(|'
    r'(?:section_label|muted)\s*\(\s*\w+\s*,|'
    r'(?:button|icon_label_button)\s*\(\s*"[^"\n]+"\s*,)'
    r'\s*(?:&?format!\(\s*)?"((?:[^"\\]|\\.)*)"'
)
KEY = re.compile(r'i18n::(tf?)\(\s*"([^"]+)"')
ARGUMENTS = re.compile(r'\s*,\s*&\[')
TOKEN = re.compile(r'"(?:[^"\\]|\\.)*"|//[^\n]*|[()\[\]{}]')
PAIR = re.compile(r'\(\s*"([a-zA-Z_]\w*)"\s*,')
SHORTCUT = re.compile(r'^\s*\("[a-z0-9_]+",\s*"([^"]+)",', re.M)
# Some keys are selected by a match or held in a static table before lookup.
# Limit this to message families so file names and dot-separated IDs can coexist.
INDIRECT = re.compile(
    r'"((?:acp\.setup\.(?:missing|sign_in)\.|boards\.table\.|editing\.draft_|exports\.menu\.|forms\.import_connections?_from|'
    r'forms\.reveal_|grants\.count_|import_rows\.(?:one_field|fields)|intervals\.|'
    r'language\.auto|options\.|sidebar\.hidden_|ui\.lines?_byte)[a-z0-9_]*)"'
)
# Paths, example input, attribution, SQL keywords and technical notation.
VERBATIM = {
    "/path/to/app.sqlite", "/absolute/path/on/server.db", "/absolute/path/to/key.p8",
    "authSource=admin&replicaSet=rs0", "application_name = billing", "UTC",
    "© OpenStreetMap contributors", "{} DEFAULT", "{} NULL", "Tx", "TTL {ttl}",
    "--acp", "MODEL=local", "{} UTC", "IP", "execute_sql", "{} ms",
}


def arguments(code, start):
    """Read names in a literal argument slice, skipping nested expressions."""
    array = ARGUMENTS.match(code, start)
    if not array:
        return None
    names = []
    depth = 0
    for token in TOKEN.finditer(code, array.end()):
        if token[0] in ("]", ")", "}"):
            if not depth:
                return names
            depth -= 1
        elif token[0] in ("[", "(", "{"):
            if not depth:
                pair = PAIR.match(code, token.start())
                if not pair:
                    return None
                names.append(pair[1])
            depth += 1
    return None


# These producers emit SQL, audit records or protocol data. A display lookup
# here can change persisted bytes or even insert new lines into SQL comments.
STABLE_OUTPUT = {
    "src/workspace/exports/schema.rs": "header",
    "src/grants.rs": "review_text",
    "src/agent/mod.rs": "as_str",
    "src/workspace/agent.rs": "audit_line",
    "src/sql.rs": "audit_label",
    "src/workspace/agent_workspace.rs": "connections_json",
}


def stable_output_errors(code, path):
    name = STABLE_OUTPUT.get(path.as_posix())
    if not name:
        return
    # rustfmt puts the closing brace at the function's own indentation.
    function = re.search(
        rf"(?ms)^( *)[^\n]*?\bfn {name}\(.*?^\1\}}", code
    )
    if function and re.search(r"\bi18n::|\.label\(\)", function[0]):
        yield f"{path}: keep {name} independent of the display language"


def source_errors(code, path, source):
    yield from stable_output_errors(code, path)
    for match in KEY.finditer(code):
        method, key = match.groups()
        if key not in source:
            yield f"{path}: missing English key {key}"
            continue
        names = arguments(code, match.end()) if method == "tf" else []
        if names is not None:
            expected = {name[1:-1] for name in PLACEHOLDER.findall(source[key])}
            if set(names) != expected or len(names) != len(expected):
                yield f"{path}: check arguments for {key}, expected {sorted(expected)}"
    for key in INDIRECT.findall(code):
        if key not in source:
            yield f"{path}: missing English key {key}"
    if path.name == "keybindings.rs":
        registry = code.split("registry! {", 1)[-1].split("\n}", 1)[0]
        for key in SHORTCUT.findall(registry):
            if key not in source:
                yield f"{path}: missing shortcut label {key}"
    if path.stem in {"tests", "e2e"} or "tests" in path.parts:
        return
    code = re.sub(
        r"(?ms)^#\[cfg\(test\)\]\s*mod tests \{.*?^\}",
        lambda match: "\n" * match[0].count("\n"),
        code,
    )
    for match in DISPLAY.finditer(code):
        value = match[1]
        if value in VERBATIM or not re.search("[A-Za-z]{2}", PLACEHOLDER.sub("", value)):
            continue
        line = code[code.rfind("\n", 0, match.start()) + 1:match.start()]
        if "//" not in line:
            number = code.count("\n", 0, match.start()) + 1
            yield f"{path}:{number}: literal UI text {value!r}"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--missing", action="store_true", help="list untranslated messages")
    args = parser.parse_args()
    english = LOCALES / "en.json"
    try:
        source = read(english)
    except ValueError as error:
        sys.exit(f"{english.name}: {error}")
    errors = []
    for path in sorted(LOCALES.glob("*.json")):
        try:
            catalog = read(path)
        except ValueError as error:
            errors.append(f"{path.name}: {error}")
            continue
        for key, value in catalog.items():
            if key not in source:
                errors.append(f"{path.name}: unknown key {key}")
            elif Counter(PLACEHOLDER.findall(value)) != Counter(PLACEHOLDER.findall(source[key])):
                errors.append(f"{path.name}: check placeholders for {key}")
        missing = source.keys() - catalog.keys()
        print(f"{path.stem}: {len(source) - len(missing)}/{len(source)} messages")
        if args.missing:
            for key in sorted(missing):
                print(f"  {key}: {source[key]}")
    # Direct calls with literal keys are the convention in src/. A missing
    # English message would otherwise show the raw key in every language.
    for path in sorted((ROOT / "src").rglob("*.rs")):
        code = path.read_text(encoding="utf-8")
        errors.extend(source_errors(code, path.relative_to(ROOT), source))
    if errors:
        sys.exit("\n".join(errors))


if __name__ == "__main__":
    main()
