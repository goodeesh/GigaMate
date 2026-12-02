# GigaMate Release & Packaging Runbook

Maintainer runbook for building, verifying, signing, and publishing GigaMate native packages (Arch/Pacman, Debian/Ubuntu APT, Fedora DNF, openSUSE Zypper) and GitHub Releases.

> [!IMPORTANT]
> `install.sh` is retired and no longer supported as of GigaMate 6.0.0. Do not attach it to new releases or document it as an install method. `uninstall.sh` stays for one release for systems installed by the legacy script.

---

## 1. One-Time Setup

### 1.1 Dedicated GPG Release Signing Key

Generate a dedicated RSA-4096 (or Ed25519/RSA) GPG key used exclusively to sign packages and repository metadata (`APT`, `RPM`, and `Pacman`):

```sh
gpg --full-generate-key
```

Recommended parameters:
- **Key type:** RSA and RSA (`4096` bits) — widely supported by `rpm`/`rpmsign`, `apt`, and `pacman-key`
- **Expiration:** e.g. `2y` (can be extended later without changing the fingerprint)
- **Real name:** `GigaMate Release Signing Key`
- **Email:** maintainer release email (e.g. `goodeesh@users.noreply.github.com`)
- **Passphrase:** strong passphrase (store in your password manager)

Export the ASCII-armored private key and add it to **GitHub Repository Settings → Secrets and variables → Actions**:

```sh
# Find the key fingerprint
gpg --list-secret-keys --keyid-format LONG "GigaMate Release Signing Key"

# Export the armored private key
gpg --armor --export-secret-keys <KEY_FPR>
```

Configure these GitHub Actions secrets:
- `GPG_PRIVATE_KEY`: full output of `gpg --armor --export-secret-keys <KEY_FPR>`
- `GPG_PASSPHRASE`: passphrase protecting the signing key (leave unset only if the key has no passphrase)

> [!NOTE]
> If `GPG_PRIVATE_KEY` is not configured, the `publish-repos` job safely skips GitHub Pages deployment while `publish-release` still uploads packages and checksums to GitHub Releases.

### 1.2 GitHub Pages (`gh-pages` branch)

1. Go to **GitHub Repository Settings → Pages**.
2. Set **Source** to **Deploy from a branch**.
3. Select branch **`gh-pages`** and folder **`/ (root)`**, then save.
4. Once published, repositories are served at `https://goodeesh.github.io/GigaMate/repo/` (with `gigamate.asc`, `gigamate.gpg`, `apt/`, `rpm/fedora/`, `rpm/opensuse/`, and `arch/any/`).

---

## 2. Dry-Run Testing Before Releasing

### 2.1 Local Arch / CachyOS Build & Migration Check

Build `gigamate` and `gigamate-dkms` locally from your working tree into `dist/arch/`:

```sh
./packaging/build-local-arch.sh
```

To live-test installation (or migration from the legacy script installer) on CachyOS/Arch:

```sh
# Optional pre-test config snapshot (migration never deletes ~/.config/gigamate)
cp -a ~/.config/gigamate ~/.config/gigamate.pre-pkg-backup

# Install both split packages locally
sudo pacman -U dist/arch/gigamate-dkms-*.pkg.tar.zst dist/arch/gigamate-[0-9]*.pkg.tar.zst

# Verify DKMS, CLI, user services, and doctor diagnostics
which gigamate
dkms status
systemctl --user status gigamate.service
gigamate doctor
```

### 2.2 Full CI Dry-Run (`workflow_dispatch`)

Before pushing a release tag, run the full build + 4-distro container verification matrix (`ubuntu`, `fedora`, `opensuse`, `arch`) without publishing anything:

- **GitHub UI:** Go to **Actions → Release → Run workflow**, keep **`dry_run: true`** checked (and optionally specify a `version` override), and click **Run workflow**.
- **GitHub CLI:**
  ```sh
  gh workflow run release.yml -f dry_run=true
  ```

This executes `build-packages` and `verify-packages` (running `./packaging/test-containers.sh` across all 4 distros) while skipping `publish-release` and `publish-repos`.

---

## 3. Cutting a Release

1. **Bump the version** everywhere the single-root-`VERSION` scheme requires:
   - [`VERSION`](../VERSION) — the source of truth.
   - [`src/gigamate/__init__.py`](../src/gigamate/__init__.py) — `__version__ = "X.Y.Z"`.
   - [`rust/Cargo.toml`](../rust/Cargo.toml) — `[workspace.package] version` (and the regenerated `rust/Cargo.lock`).
   - [`src/gigamate_acpi/dkms.conf`](../src/gigamate_acpi/dkms.conf) — `PACKAGE_VERSION="X.Y.Z"`.
   - [`src/gigamate_acpi/gigamate_acpi.c`](../src/gigamate_acpi/gigamate_acpi.c) — `#define DRIVER_VERSION "X.Y.Z"`.

   [`tests/test_acpi_module_source.py`](../tests/test_acpi_module_source.py) reads the root `VERSION` file and **fails if any of those copies drift**, so the release cannot ship half-bumped. Update release notes and `README.md` / `docs/` version references as needed.
2. **Run local tests** to confirm a clean tree:
   ```sh
   QT_QPA_PLATFORM=offscreen python -m pytest tests/ -q
   cargo test --manifest-path rust/Cargo.toml --workspace
   ```
3. **Commit, tag, and push:**
   ```sh
   git add VERSION src/gigamate/__init__.py rust/Cargo.toml rust/Cargo.lock \
     src/gigamate_acpi/dkms.conf src/gigamate_acpi/gigamate_acpi.c
   git commit -m "chore(release): bump version to vX.Y.Z"
   git tag -a vX.Y.Z -m "GigaMate vX.Y.Z"
   git push origin main vX.Y.Z
   ```

### What CI Does Automatically on `v*` Tags

1. **`build-packages`**: Builds `.deb` (Debian/Ubuntu), `.rpm` (Fedora & openSUSE), `.pkg.tar.zst` (Arch), `gigamate.tar.gz.sha256`, and `SHA256SUMS`.
   - The `.deb` and `.rpm` packages are built inside a **`debian:12`** container, giving them a **glibc 2.36** runtime baseline; Arch packages are built in **`archlinux:base-devel`**.
   - Prebuilt package architectures are explicit: **`amd64`** for Debian/Ubuntu, **`x86_64`** for Fedora and openSUSE RPM and Arch. `gigamate-dkms` stays architecture-independent (**`all`** for deb, **`noarch`** for RPM, **`any`** for Arch).
   - Staging always uses the two-argument form `packaging/stage.sh <version> <out-dir>`; there is no install-method marker.
2. **`verify-packages`**: Runs `./packaging/test-containers.sh` in clean containers for `ubuntu`, `fedora`, `opensuse`, and `arch` (install, legacy-config migration check, CLI smoke test, packaged Center UI launch, and uninstall).
3. **`publish-release`**: Creates or updates the GitHub Release for `vX.Y.Z` and uploads all packages and checksums. Tags containing `-a`, `-b`, `-rc`, `alpha`, or `beta` are automatically marked as **prereleases**.
4. **`publish-repos`** *(stable tags only, requires `GPG_PRIVATE_KEY`)*: Signs all packages and repository metadata via `./packaging/publish-repos.sh` and deploys the static tree to the `gh-pages` branch. The APT repository publishes **both `amd64` and `all`**, so clients should use `deb [arch=amd64 signed-by=...]`.

---

## 4. Abort / Rollback Runbook

If anything fails or looks wrong during local verification, a prerelease, or a release cut:

### 4.1 Rollback Local CachyOS / Arch System (< 1 minute)

```sh
# 1. Remove the native packages (pacman removes /usr files and DKMS hook removes module)
sudo pacman -Rns gigamate gigamate-dkms

# 2. Switch back to a known-good branch or tag and rebuild/reinstall the native packages
git checkout main
./packaging/build-local-arch.sh
sudo pacman -U dist/arch/gigamate-dkms-*.pkg.tar.zst dist/arch/gigamate-[0-9]*.pkg.tar.zst

# 3. Restore config backup only if needed (the package hook already preserves ~/.config/gigamate)
# cp -a ~/.config/gigamate.pre-pkg-backup/. ~/.config/gigamate/
```

### 4.2 Rollback Git / CI / Published Release State

1. **Unmerged packaging branch:**
   ```sh
   git branch -D <release-branch>
   ```
2. **Bad or test prerelease tag & GitHub Release:**
   ```sh
   # Remove remote and local tag
   git push --delete origin vX.Y.Z
   git tag -d vX.Y.Z

   # Delete the GitHub Release (if already created)
   gh release delete vX.Y.Z --yes
   ```
3. **Revert `gh-pages` repository state (if `publish-repos` already deployed):**
   - Revert `gh-pages` to the previous known-good commit and force-push:
     ```sh
     git fetch origin gh-pages
     git checkout -B gh-pages origin/gh-pages
     git reset --hard HEAD~1
     git push --force-with-lease origin gh-pages
     git checkout main
     ```
   - Or, if no prior stable repo existed yet, disable GitHub Pages temporarily in **Settings → Pages** and ship the packages directly through the GitHub Release assets with zero user impact.
