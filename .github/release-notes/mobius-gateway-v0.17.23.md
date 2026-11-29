# möbius gateway 0.17.23

Create scheduled automations and connect watches from GitHub, AgentMail, custom webhooks, or local scripts. Test the sender before saving, filter which events wake a Bot, and inspect recent deliveries.

This release requires clients that speak `wire-1`. For an existing gateway, stop writers, verify an independent backup of the configuration and both SQLite stores, and convert the stopped state to `storage-1` before starting this release.
