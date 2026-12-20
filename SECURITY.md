# Reporting a vulnerability in Seadive

Use [GitHub's private vulnerability report form](https://github.com/pagebook1/seadive/security/advisories/new).
If the form is unavailable, open an issue asking the maintainer to enable private
reporting. Keep the details out of public issues, pull requests and build logs.

Include the affected version or commit, macOS version, permissions granted,
expected behavior, observed impact and the smallest steps that reproduce the
issue with synthetic data. Mention whether the problem affects the direct task
path, the Claude Code planner or both, if known.

Examples include a task bypassing a confirmation, input continuing after Stop,
or an unexpected disclosure of screen contents. Never attach credentials,
personal screenshots, recordings, transcripts or the local history database.

## Testing safely

Seadive can operate the keyboard and pointer, and planned tasks can send screen
images to Claude. Use an isolated test account with dummy data and close private
windows. Avoid running unreviewed builds with desktop permissions. If the app
acts unexpectedly, use Stop or press Escape twice. Quit Seadive and revoke its
permissions in System Settings under Privacy & Security if needed.
