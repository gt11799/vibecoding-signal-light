## Project guidance

- For installation, hardware flashing, or end-to-end setup tasks, read
  `AI-SETUP.md` first and follow its verification gates in order.
- Never commit machine-local configuration or credentials. Real lamp settings
  belong in `local.env`; real WiFi credentials belong in
  `firmware/esp32c3/wifi.json`. Both are gitignored. Keep only placeholder
  values in the corresponding `*.example` files.
- Start runtime validation with `./scripts/signal-light ... --dry-run`. Any
  claim about physical lamp colors, pin polarity, or brightness requires the
  user to confirm what they can see.
- Before committing runtime changes, run the formatting, Clippy, debug-test,
  and release-test commands documented in `README.md`.

<!-- SPECKIT START -->
For additional context about technologies to be used, project structure,
shell commands, and other important information, read the current plan
at specs/001-rust-runtime-migration/plan.md
<!-- SPECKIT END -->
