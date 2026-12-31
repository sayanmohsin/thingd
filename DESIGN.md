---
name: Thingd dashboard design
---

# Thingd dashboard design

This guidance covers the public CLI dashboard. Thingd Cloud owns its own
interface and design system. The dashboard implementation is the source for
current styling and behavior, especially
[`app.css`](./packages/thingd-cli/src/dashboard/frontend/src/app.css),
[`App.svelte`](./packages/thingd-cli/src/dashboard/frontend/src/App.svelte),
and the dashboard components beside them.

## Visual direction and themes

The dashboard uses a workbench layout with a sidebar, content panels, and
light, dark, and system appearance choices. Use the semantic CSS variables
defined by the active theme for surfaces, text, borders, status, and actions.
The current light theme uses warm neutral surfaces and a rust-colored primary
action. The dark theme uses dark neutral surfaces and a lighter rust accent.
Check both themes when changing colors or contrast.

## Typography and components

The active base font stack starts with Inter and falls back to system sans-serif
fonts. Reuse the existing button, form, panel, status, and code styles before
adding new variants. Give destructive and confirmation actions a clear label
and use the existing semantic action colors.

## Layout and accessibility

Preserve the responsive behavior in `app.css` when changing navigation,
tables, or forms. Use semantic controls, visible keyboard focus, accessible
labels, and clear loading, empty, and error states. Verify behavior with the
dashboard browser tests in [testing](./docs/testing.md), and inspect changed
screens in both themes and at narrow and wide widths when possible.
