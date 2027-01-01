# Translating DBDelve

You can contribute a few messages at a time from GitHub's file editor. You
don't need Rust to edit or check a translation.

1. Open [the English messages](locales/en.json) and find the text you see in
   DBDelve. The key on the left identifies where it appears.
2. Edit your language's file in [locales](locales/). Copy any missing entries
   from English, translate only the text on the right, and keep the file sorted
   by key. Leave out messages you're unsure of. DBDelve will display English.
3. Open a pull request with the language and the screens you worked on. Mention
   any wording you'd like a second opinion on. Screenshots with private data
   removed are useful for showing clipping or ambiguous wording.

For example, the English menu entry `"menu.quit": "Quit {app}"` becomes
`"menu.quit": "退出 {app}"` in [Simplified Chinese](locales/zh-CN.json).
You can move `{app}` wherever the sentence needs it. Keep the spelling, braces
and number of occurrences. DBDelve fills it in at runtime.

Translate whole messages. Keep SQL, identifiers, product names, paths,
shortcuts and URLs intact. For controls that write or discard data, preserve
the difference between previewing a change and applying it.

## Check your work

Run `python3 dev/i18n.py` from the repository root, or let GitHub run it on
your pull request. It prints each file's coverage. Add `--missing` to see each
untranslated message. The check also flags missing English keys and literal
text at common UI call sites. Review dynamic messages and screenshots separately.
Missing translations are fine. Duplicate keys, empty values, unknown keys,
malformed JSON and mismatched placeholders fail the check.

If you build DBDelve, rebuild after editing a file. Catalogs are embedded in
the app. Choose **Settings → General → Display language** or search for
**Select language** in the command palette. Check that you can switch back
to English, and that your preference survives a restart.

## Start another language

Check [the i18n issue](https://github.com/ShayanAbbas1/dbdelve/issues/285)
for others working on the language. Create a UTF-8 file named for its BCP 47
tag, such as `locales/ko.json` or `locales/zh-TW.json`. Start with the language
picker and menus. Include the language's native name in your pull request.

A maintainer can wire up the picker before release. A JSON file alone doesn't
enable a language. Register the embedded file, native name, saved tag, system
locale matching and fallback in [src/i18n.rs](src/i18n.rs). Add a cache for
the language in [setting_rows](src/settings_panel.rs) and test switching,
search, and loading a saved preference. Check the picker at narrow widths.
