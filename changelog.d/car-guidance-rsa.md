### Security

- **The RSA library is updated for RUSTSEC-2023-0071.** That report is about programs that work with a private RSA key: the time they need can give the key away. OwnHealth uses the library only to check signatures with public keys, when you sign in through an OIDC provider or with a passkey. It holds no private RSA key, so no key of yours was at risk through this.
