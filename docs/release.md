# Releasing

A release starts the same way either way:

```sh
scripts/release.sh 0.2.0                # sets the version, commits, tags v0.2.0
```

Then build it on your Mac, signed and notarized, or let GitHub build it.

## On your Mac

```sh
scripts/release-mac.sh                  # builds, notarizes and publishes v0.2.0
```

It builds the app for Apple Silicon and Intel, signs both with the Developer
ID Application certificate in your keychain, and has Apple notarize each app
and disk image. Then it pushes `main` and the tag and publishes the release
with `SHA256SUMS.txt` and the same notes as below. The certificate and the
notary credentials never leave your Mac. The workflow still runs for the tag,
finds the release already built, and builds nothing.

`scripts/make-dmg.sh` makes each disk image, here and on GitHub alike: its
window shows the app, an arrow and Applications to drag it to. The background
is drawn by `scripts/dmg/background.swift` and the layout is in
`scripts/dmg/settings.py`; the first run installs
[dmgbuild](https://github.com/dmgbuild/dmgbuild) into `target/dmg-venv`.

Once, before the first release:

```sh
xcrun notarytool store-credentials tableminus-notary --apple-id <you> --team-id <team>
rustup target add x86_64-apple-darwin   # on Apple Silicon, for the Intel build
gh auth login
```

`NOTARY_PROFILE=name` uses another notarytool profile.

## On GitHub

```sh
git push origin main v0.2.0             # builds and publishes it
```

The tag runs `.github/workflows/release.yml`. It builds the app on GitHub's
macOS runners for Apple Silicon and Intel, and publishes a disk image and a
zip of each as a GitHub release, with `SHA256SUMS.txt` and notes made from
the commits since the last tag (features, fixes, performance). The release
stays a draft until every build is up; running a failed workflow again
picks up the same draft. A tag that doesn't match `Cargo.toml`'s version
stops before anything is built.

Without these repository secrets the app is signed ad hoc, and the notes
say how to open it; with them it's signed with a Developer ID, hardened, and
notarized:

| Secret | What |
| --- | --- |
| `MACOS_CERTIFICATE` | The Developer ID Application certificate with its private key, exported from Keychain Access as `.p12`, in base64 (`base64 -i cert.p12 \| pbcopy`) |
| `MACOS_CERTIFICATE_PASSWORD` | The `.p12`'s password |
| `NOTARY_KEY` | An App Store Connect API key (`.p8`), in base64 |
| `NOTARY_KEY_ID` | That key's ID |
| `NOTARY_ISSUER_ID` | Its issuer ID |
