# Contributing to LiVox

Thanks for helping! LiVox is maintained on a best-effort basis, so answers can take a few days.

## Reporting a bug

Open an issue with the *Bug report* form. The version, your Windows version and GPU, how you
installed it and the steps that make it happen save a lot of back-and-forth. Security problems go
privately through [SECURITY.md](SECURITY.md), never in a public issue.

## Proposing a feature

LiVox aims to stay light: small executable, low CPU and memory while recording or streaming.
For anything bigger than a small fix, open an issue first and describe the problem it solves, so
no work is lost on a pull request that cannot be merged.

## Pull requests

- One topic per pull request, with a description of what changes, why, how you tested it and
  what you could not test (for example hardware you do not have).
- Build and test as described in the README's
  [Building from source](README.md#building-from-source) section, and run before pushing:

  ```sh
  cargo test --locked
  cargo clippy --locked --all-targets -- -D warnings
  ```

- New behaviour comes with a test where it can be tested without a screen or a device. Changes
  that only a person can check (capture, encoding, the interface) say in the pull request what was
  tried by hand.
- Changes on the recording or streaming path say what they cost: CPU and memory, and the size of
  `livox.exe`, measured before and after.
- Every text in the interface goes through `tr!` in Spanish and English, and needs its
  translation in each table in `src/i18n/`. A test checks that none is missing.
- User-visible changes get a line under `[Unreleased]` in [CHANGELOG.md](CHANGELOG.md).
- The code is not formatted with rustfmt: please do not reformat code you do not change.
- New dependencies need a good reason, as they add to the size and to what has to be trusted.
  Their licenses must be accepted by `deny.toml`.

Code written with an AI assistant is welcome on the same terms: you have read it, built it and
tested it, and you say so in the pull request.

By contributing you agree that your contribution is licensed under the [MIT license](LICENSE).
