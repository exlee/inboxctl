# Releasing inboxctl

GitHub Actions owns the release. The pipeline is split at every expensive or
externally fallible boundary, so a failure resumes from the artifact before
it:

1. the version job reads the series from `Cargo.toml` and the tags, tests
   and Clippy run through `rust-checks.yml`, and the build job compiles the
   app exactly once and saves `inboxctl-build.zip`;
2. the signing job restores that app and puts the Developer ID signature on
   it without compiling, saving `inboxctl-signed.zip`;
3. the notarization job restores the signed app, notarizes and staples it,
   and saves the finished `inboxctl.zip` with its checksum;
4. the disk-image job wraps the stapled app in `inboxctl.dmg`, signs,
   notarizes and staples the image itself. The window it opens to, the
   picture behind it (`assets/dmg-background@2x.png`) and where the two
   icons sit are a `.DS_Store` written by `dev/dsstore.rb`, so no Finder
   and no login session is needed on the runner;
5. the last job publishes the Mac ZIP and DMG, the Linux archive and their
   checksums on GitHub Releases.

Use **Re-run failed jobs**, not **Re-run all jobs**: stage artifacts stay on
the run, so a failed notarization starts from the signed app, with no rebuild.

Add the CI label to a pull request to run tests and Clippy on Linux.
Release pushes also run both checks. Only the Mac build, signing,
notarization and disk image jobs use macOS.

## Versions

`Cargo.toml` names the MAJOR.MINOR series. The patch is one past the highest
`vMAJOR.MINOR.N` tag, or `.0` for a series with no tag yet; `dev/release.rb`
does the arithmetic and `ruby dev/test/release_test.rb` checks it. The
version job writes the result into `Cargo.toml` and `Cargo.lock` in the
checkout only, so `env!("CARGO_PKG_VERSION")` in the binary, the bundle's
`Info.plist` and the tag all say the same thing. Nothing commits the bump;
the tag is the record.

When starting a new series, change `Cargo.toml` and the adjacent `run-name`
and `RELEASE_SERIES` at the top of `.github/workflows/release.yml`. The
version job refuses a mismatch before building.

Locally, `RELEASE_VERSION=1.0.9 task bundle-prod` builds, signs and
notarizes that version; without the variable the manifest's own version is
what ships.

## One-time setup

### Secrets, from 1Password

The certificate and the notary key live in the **Inboxctl**
vault, in one item titled `CI Secrets`. Every field is named after the
secret it becomes, so each one reads as `op://Inboxctl/CI Secrets/<NAME>`;
the two file fields are attachments renamed to match.

| Field | Kind | Value |
|---|---|---|
| `APPLE_CERTIFICATE_P12_BASE64` | file | The **Developer ID Application** certificate and its private key, exported together from Keychain Access as a `.p12`. |
| `APPLE_CERTIFICATE_PASSWORD` | text | The password chosen while exporting it. |
| `APPLE_NOTARY_KEY_P8_BASE64` | file | The App Store Connect **Team API key**, which Apple offers once. |
| `APPLE_NOTARY_KEY_ID` | text | The key ID App Store Connect shows. |
| `APPLE_NOTARY_ISSUER_ID` | text | The issuer UUID under Users and Access > Integrations. |

The key and the certificate must belong to the same Apple team, the one
`PROD_IDENTITY` in `Taskfile.yml` names.

Signed in to `op`, the item is created in one call:

```sh
op item create --vault Inboxctl --category "Secure Note" --title "CI Secrets" \
  "APPLE_CERTIFICATE_PASSWORD[password]=THE-EXPORT-PASSWORD" \
  "APPLE_NOTARY_KEY_ID[text]=XXXXXXXXXX" \
  "APPLE_NOTARY_ISSUER_ID[text]=xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx" \
  "APPLE_CERTIFICATE_P12_BASE64[file]=/path/to/certificate.p12" \
  "APPLE_NOTARY_KEY_P8_BASE64[file]=/path/to/AuthKey_XXXXXXXXXX.p8"
```

An attachment keeps the name of the file it came from, so rename the two
files to `APPLE_CERTIFICATE_P12_BASE64` and `APPLE_NOTARY_KEY_P8_BASE64`
before attaching them, or rename the attachments afterwards in the app.

Attach the two files themselves; do not run them through `base64` first.
The `_BASE64` in a name describes the GitHub secret, not the vault, and
`ci:secrets` encodes what it reads. An attachment that was encoded anyway
is decoded once and taken, so a vault filled the other way keeps working.

`ci:secrets` reads the two attachments with `op read --out-file` and checks
their first bytes before sending them: stdout is a text channel and trims
the last byte of a file that ends in a newline, which the signing job only
reports later as `SecKeychainItemImport: Unable to decode the provided
data`. An attachment that is empty, or is not the format its name claims,
stops the task here.
Rotating one value later is `op item edit "CI Secrets" --vault Inboxctl
"<NAME>[text]=..."`, then `task ci:secrets` again.

Then, signed in to both `op` and `gh`:

```sh
task ci:setup            # production environment
task ci:secrets          # 1Password -> GitHub environment secrets
DRY_RUN=1 task ci:secrets  # only check the vault
```

`ci:secrets` also mints `APPLE_KEYCHAIN_PASSWORD`, the password of the
throwaway keychain CI imports into; it is generated on every sync and kept
nowhere. Re-run the task after rotating anything in the vault.

`OP_VAULT=`, `OP_ITEM=`, `GH_REPOSITORY=` and `GH_ENVIRONMENT=` override the
defaults.

### The signing canary

**Actions > Signing canary > Run workflow** does the signing half on its
own: it imports the Developer ID certificate the way the release does,
prints what the keychain and both search lists then hold, and signs one
small binary. No build, no notarization, no upload, no tag, and it takes
seconds. Use it to answer a certificate or keychain question instead of
spending an hour of release on the answer. It reads the same `production`
secrets, so a required reviewer on that environment gates it too, and its
cleanup prunes the shared search list the way the release does.

Optionally add a required reviewer to the `production` environment under
**Settings > Environments**: the signing, notarization and disk-image jobs
wait for approval, the build does not.

## Day-to-day release

```sh
jj bookmark set release -r @
jj git push --bookmark release
```

Then watch **Actions > Release**. A release is published only when the
checks, the signature, notarization, stapling, archive verification and the
disk image all succeed. **Run workflow** on the `release` branch does the
same by hand.
