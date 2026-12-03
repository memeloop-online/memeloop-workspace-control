---
id: settings
title: Settings
sidebar_label: Settings
sidebar_position: 6
---

# Settings

The console has one **Settings** navigation entry for personal preferences and
administrative controls. Older `#administration` links continue to open it.

![Settings overview](/img/screenshots/settings-desktop.png)

## Find a setting

Search by title, description, or related term. Choose **Personal**,
**Organization**, or **System** to narrow the results. Results reflect your
role and API-key scopes.

![Search narrowed to the appearance and language section](/img/screenshots/settings-search.png)

Personal settings include your profile, appearance (theme and language), and API
keys. Organization settings include current organization selection and permitted
organization-level controls, including users and roles. System administrators see the system-level
management sections. See [Administration](./administration.md) for the available
management capabilities and their REST endpoints.

## Copy an API key again

Open **Personal → API keys** and choose **Copy** next to your key. If MWC retained the key value, you can copy it again after
refreshing the page. Save the value in a password manager. Administrators
with key management permissions can copy a user's retained key from
**Organization → Users and roles → Credential configuration**.

![Personal API key list](/img/screenshots/user-api-keys.png)

For an older key stored only as a hash, create a replacement, update the clients
that use it, then revoke the old key.

## Injection settings

Workspace injection items support **environment variables and files**, as well
as SSH public keys. They are managed separately from API keys. See
[Environment variables and files](./credentials-and-files.md) for scopes and precedence.
