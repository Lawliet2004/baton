# Security

Please report vulnerabilities privately: on GitHub, open the **Security** tab
and choose **Report a vulnerability**. Do not open a public issue.

Only the latest version is supported. The security model and its known limits
are described in the [README](README.md#security). Examples of what counts as a
vulnerability:

- A check runs without approval, or an agent can choose the command.
- A tool reads or reveals a file outside the repo.
- A failing or stale result is shown as a current pass.
