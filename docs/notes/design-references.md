# Design references for the panel

Recorded 2026-12-13, on the owner's word while deploying a project through both products.

## The two references

- **GitLab** (gitlab.com, the current UI). The owner likes its design overall.
- **Cloudflare dashboard, the redesigned one** (December 2026), in particular the Workers & Pages
  flow for importing a repository. The owner's verdict: thoroughly worked out, a lot of real work in
  it, and close to what he is building himself. He had been critical of Cloudflare's dashboard for
  the previous five years, so this is about the redesign specifically.

## What was on screen in the Cloudflare flow

Taken from the screenshots of that session ("Create an app" → "Set up your application"); these are
observations, not a list the owner dictated:

- One card per step, with the list of steps on the right ("Select a method", "Select a repository",
  "Create and deploy") and the current one marked.
- The chosen repository shown as a single row at the top of the card, with a link out.
- Plain labelled fields for project name, build command, deploy command and preview command, each
  prefilled with a sensible default; optional ones say "Optional", and an info icon explains a field
  instead of helper text under it.
- Two switches in one bordered group for the yes/no choices (preview builds, access protection).
- "Advanced settings" collapsed by default: path, API token (created automatically, with a
  dismissible note saying so) and build variables with an "Encrypt" action per value.
- "Back" on the left and one primary "Deploy" button on the right of the card's footer.

## How to use this

When designing Maurice's own create and deploy flows (service form, project import, plan/apply),
look at these two products first. Nothing here is a decision to copy a specific screen.
