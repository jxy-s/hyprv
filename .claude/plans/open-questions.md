# hyprv: open questions

Pick one before starting work in the affected area. Index: [`../PLAN.md`](../PLAN.md).

1. **Restoring torn-off windows.** Only the first window's position and tabs are saved. Restoring the others needs a layout per window in `settings.json`.
2. **Settings migrations.** New fields are additive and unknown ones are kept. Revisit if a field is ever renamed or removed.
