# Registry Schema Specification

## 1. Per-Plugin Submission File (`plugins/<id>.json`)

Each registered plugin has exactly one JSON file at `plugins/<id>.json`. The filename stem MUST match `"id"`.

```json
{
  "id": "jwt-auditor",
  "repo": "owner/floatsuite-jwt-auditor",
  "commit": "0123456789abcdef0123456789abcdef01234567",
  "version": "1.0.0",
  "displayName": "JWT Auditor",
  "description": "Inspect and audit JWT tokens in live HTTP traffic.",
  "author": "owner",
  "homepage": "https://github.com/owner/floatsuite-jwt-auditor",
  "license": "MIT",
  "categories": ["auth", "security"],
  "minSdkVersion": "2.8",
  "subdir": ""
}
```

### Field Rules

| Field | Required | Rules |
| --- | --- | --- |
| `id` | Yes | `^[a-z0-9][a-z0-9_-]{1,63}$`, must match `plugins/<id>.json`, `package.json` (`floatsuite.id` or `name`), and JS `manifest.id`. |
| `repo` | Yes | GitHub `owner/repo` slug (1 repo = 1 plugin). |
| `commit` | Yes | Exact 40-character lowercase hex Git commit SHA (no branch names or mutable tags). |
| `version` | Yes | Non-empty SemVer string; must match `package.json` `version` and JS `manifest.version`. |
| `displayName` | Yes | Human-readable title shown in FloatSuite Plugin Store. |
| `description` | Yes | Concise summary of plugin functionality. |
| `author` | Yes | Author handle or organization name. |
| `homepage` | No | `http(s)://` URL (typically the GitHub repository URL). |
| `license` | No | SPDX license identifier (e.g. `MIT`, `Apache-2.0`). |
| `categories` | No | Array of short category tags (e.g. `["security", "recon", "codec", "api"]`). |
| `minSdkVersion` | No | Minimum FloatSuite Plugin SDK version (e.g. `"2.8"`). |
| `subdir` | No | Optional relative subdirectory inside the repo (default `""` = repository root; no `..` or backslashes). |

## 2. Plugin Repository Layout

Every plugin repository must contain a valid `package.json` and entry module (default `index.js`, or `main` in `package.json`):

```text
my-floatsuite-plugin/
├── package.json       # Required: name, version, main, description, floatsuite.{id, displayName, ...}
├── index.js           # Required: ESM entry exporting manifest + render/hooks
└── lib/               # Optional pure-JS ESM sub-modules & JSON assets
```

## 3. Auto-Generated `index.json`

Do **not** edit `index.json` manually in PRs. After merge to `registry`, `.github/workflows/verify-registry.yml` runs `floatsuite-plugin-verify build-index` to populate `sha256`, `capabilities`, `verifiedAt`, and `generatedAt`.
