# OpenID Connect (OIDC) with Authelia

Naslos supports enabling Authelia's native OpenID Connect 1.0 provider so
OIDC-capable apps (such as Immich, Nextcloud, Forgejo, Gitea, Paperless-ngx,
and Outline) can authenticate directly against your Naslos LDAP identities with
Authelia 2FA.

## Discovery endpoint

When enabled, the OIDC discovery document is served at:

```
https://<your-domain>/authelia/.well-known/openid-configuration
```

## Enabling OIDC

OIDC is opt-in (`oidc.enabled: false` by default). Enable it in your Helm
values override and mount the generated `naslos-authelia-oidc` Secret into
Authelia:

```yaml
oidc:
  enabled: true
  clients:
    - client_id: immich
      client_name: Immich
      # Generate with: authelia crypto hash generate pbkdf2 --variant sha512
      client_secret: "$pbkdf2-sha512$310000$..."
      public: false
      authorization_policy: two_factor
      redirect_uris:
        - "https://immich.example.com/auth/login"
        - "https://immich.example.com/user-settings"
        - "app.immich:///oauth-callback"
      scopes:
        - openid
        - profile
        - email
      userinfo_signed_response_alg: none
      token_endpoint_auth_method: client_secret_post

authelia:
  secret:
    additionalSecrets:
      naslos-authelia-oidc:
        path: naslos-authelia-oidc
        items:
          - key: hmac-secret
            path: hmac-secret
          - key: jwk-rsa.pem
            path: jwk-rsa.pem
```

## Secret handling

- `templates/authelia-oidc.yaml` generates a 64-character `hmac-secret` and an
  RS256 `jwk-rsa.pem` private key on first install and preserves them across
  upgrades using Helm's `lookup` function.
- `templates/authelia-config.yaml` references both values through Authelia's
  `secret` file template filter (`/secrets/naslos-authelia-oidc/...`), so no
  private key or HMAC secret is ever written to the `authelia-config` ConfigMap.
