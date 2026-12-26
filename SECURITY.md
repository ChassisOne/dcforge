# Security

## Reporting a problem

Please don't open an issue for a security problem. Use [private vulnerability reporting](https://github.com/ChassisOne/dcforge/security/advisories/new) instead: "Report a vulnerability" on the Security tab of the repository.

Please describe what an attacker can do, how to reproduce it, and the version (last line of `dcforge --help`). You will get an answer as soon as a maintainer has read it. We will work on a fix with you and name you in the advisory, if you want that.

Only the latest release gets security fixes.

## What counts

A dev container configuration is trusted code: it can run commands on your computer with `initializeCommand` and mount any folder. That a configuration which you started can do so is not a vulnerability. The [guide](docs/guide.md#security) lists what a configuration can do.

These are examples of what is one:

- A Feature, Template or image that writes to or reads from your computer beyond what the specification allows, for example through a crafted archive.
- Credentials or secrets that are sent to the wrong server, or end up in the log, in the list of processes, or in files that others can read.
- A configuration that causes something bad only by being read, for example by `read-configuration`.
- Another user of the same computer who can change what you build.
