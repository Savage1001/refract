# Contributing

Refract is under development. Before starting a substantial change, open an issue to discuss its scope. Include reproduction steps, expected and actual behavior, and relevant versions when reporting a bug. Do not include private project contents, credentials, or chat history in public reports.

Report security vulnerabilities privately as described in [SECURITY.md](SECURITY.md).

## Development

Use stable Rust and follow the [native build and test instructions](native/README.md). Run the checks relevant to your change and describe any checks you could not run. Follow the task ID allocation rules in [TODO.md](TODO.md) when editing the roadmap.

## Continuous integration

Relevant pull requests run Rust tests, native desktop checks, and installer verification on GitHub-hosted runners. The release workflow builds and verifies installer artifacts before publishing. See [GitHub maintenance setup](docs/github-maintenance.md).

Contributions are subject to the project's [MIT License](LICENSE). Third-party components have their own licenses. See the [distribution review](docs/third-party-review.md).
