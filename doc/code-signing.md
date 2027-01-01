# Code signing

The job `sign-windows` of the release workflow signs every `.exe` and `.dll` file of the
Windows archive with [ssign](https://github.com/Le-Syl21/ssign). The certificate is a
personalized
[Open Source Code Signing](https://shop.certum.eu/open-source-code-signing-on-simplysign.html)
certificate from Certum. Certum keeps the private key in its cloud. GitHub only stores
the login.

## Settings

| Name              | Type                                | Value                                        |
| ----------------- | ----------------------------------- | -------------------------------------------- |
| `CERTUM_EMAIL`    | Secret of the environment `signing` | E-mail address of the Certum account         |
| `CERTUM_OTP`      | Secret of the environment `signing` | TOTP seed, as `otpauth://` address or base32 |
| `WINDOWS_SIGNING` | Repository variable                 | `true` turns signing on                      |

```bash
gh secret set CERTUM_EMAIL --env signing -R neetandev/neetan
gh secret set CERTUM_OTP --env signing -R neetandev/neetan
gh variable set WINDOWS_SIGNING --body true -R neetandev/neetan
```

The environment `signing` admits the branch `master` and `v*` tags.

Anyone with the seed and the e-mail address can sign as the certificate holder. Keep the
seed in a password manager. ssign receives the seed too. Audit its changes before you
raise the pinned version.

## New certificate

1. Order and activate the certificate at Certum.
2. Read the SimplySign QR code with a normal QR code reader and save the `otpauth://`
   address. Then scan the code with the SimplySign app.
3. Store the secrets and set the variable.
4. Start the "Release" workflow by hand on `master`. It publishes nothing.
5. Check the files of the artifact `neetan-dev-<run number>-x86_64-pc-windows-msvc` with
   `Get-AuthenticodeSignature`. The status must be `Valid`.

A certificate is valid for 365 days. Files that are already signed stay valid through
their timestamp. After a renewal, update `CERTUM_OTP` if the QR code changed and repeat
the steps 4 and 5. SmartScreen can warn again until the new certificate has a reputation.

## Problems

- The signing job fails: a secret is missing or a signature is invalid. Nothing gets
  published. Fix the cause and select "Re-run all jobs".
- A published release is unsigned: make a new release. A re-run of the old one can
  publish the next draft under the old tag.
- The seed leaked: ask Certum to reset the SimplySign access and to confirm that the
  old seed no longer works. Replace `CERTUM_OTP`. Ask for a revocation if someone else
  signed files.
