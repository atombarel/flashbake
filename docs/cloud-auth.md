# Cloud registry authentication

Flashbake uses Docker credentials first, including configured helpers and
identity tokens. If Docker lookup returns no credentials (including a helper
error), Flashbake can obtain credentials directly for explicitly enabled
registries. This applies wherever Flashbake opens a registry, including
mirrors, cache imports and exports. Each host is evaluated separately.

Set `FLASHBAKE_CLOUD_AUTH` in the Flashbake process environment to a
comma-separated list of exact lowercase registry names. For example,

```sh
export FLASHBAKE_CLOUD_AUTH=123456789012.dkr.ecr.eu-west-1.amazonaws.com,europe-west1-docker.pkg.dev,myteam.azurecr.io
```

The default list is empty. Unlisted hosts keep anonymous fallback. Wildcards,
ports, URLs and repository paths never grant access. A selected host must
match a supported registry format and use verified HTTPS. Missing credentials
or a failed exchange stop that registry attempt. Cloud exchanges reject
redirects and report failures without response bodies. No instance metadata
endpoint, provider CLI or credential file discovery is used.

Keep assertions outside the build context and supply them as readable files
containing a single raw JWT (up to 64 KiB). Never pass credentials as build
arguments. Grant only the repository permissions required by the build.
Flashbake obtains credentials when opening a registry and does not persist
them to Docker config or renew them in the background.

## AWS private ECR

For `<12-digit-account>.dkr.ecr.<region>.amazonaws.com`, configure a role
trusting the workload's OIDC provider. For example, with an EKS projected token,

```sh
export AWS_ROLE_ARN=arn:aws:iam::123456789012:role/flashbake
export AWS_WEB_IDENTITY_TOKEN_FILE=/var/run/secrets/eks.amazonaws.com/serviceaccount/token
```

Flashbake uses regional STS AssumeRoleWithWebIdentity with
`AWS_ROLE_SESSION_NAME` (default `flashbake`). If either `AWS_ACCESS_KEY_ID`
or `AWS_SECRET_ACCESS_KEY` is set, both are required and take precedence over
web identity. Include `AWS_SESSION_TOKEN` for temporary keys. The credentials
sign [GetAuthorizationToken](https://docs.aws.amazon.com/AmazonECR/latest/APIReference/API_GetAuthorizationToken.html)
in the registry region. Grant `ecr:GetAuthorizationToken` and the required
repository actions. Public ECR, FIPS endpoints and AWS profiles are unsupported.

## Google Artifact Registry and GCR names

Supported names are `<location>-docker.pkg.dev`, `gcr.io`, `us.gcr.io`,
`eu.gcr.io` and `asia.gcr.io`. For Workload Identity Federation, grant the
federated principal direct repository access and set the provider audience.

```sh
export FLASHBAKE_GOOGLE_AUDIENCE=//iam.googleapis.com/projects/123456789/locations/global/workloadIdentityPools/ci/providers/oidc
export FLASHBAKE_GOOGLE_TOKEN_FILE=/run/secrets/google-oidc.jwt
```

Flashbake exchanges the JWT at [Google STS](https://cloud.google.com/iam/docs/reference/sts/rest/v1/TopLevel/token)
with the cloud-platform scope and uses the access token as the password for
`oauth2accesstoken`. A pre-issued `GOOGLE_OAUTH_ACCESS_TOKEN` takes precedence.
ADC JSON files and service account impersonation are unsupported.

## Azure Container Registry

For `<registry>.azurecr.io` in Azure public cloud, configure a federated
identity credential for the workload and grant the identity registry access.
Use the values injected by Azure Workload Identity or supply
`AZURE_TENANT_ID` (tenant GUID), `AZURE_CLIENT_ID` and
`AZURE_FEDERATED_TOKEN_FILE`. Flashbake requests an
[ACR-scoped Entra token](https://learn.microsoft.com/en-us/azure/container-registry/container-registry-disable-authentication-as-arm)
and exchanges it at the exact registry's `/oauth2/exchange` endpoint.
It uses the returned refresh token as the Docker password with the all-zero
GUID username. Managed identity metadata and custom domains are unsupported.

## Offline verification

Run `cargo test --locked --offline --bin flashbake registry_config::cloud_auth`
with dependencies cached. Tests use synthetic assertions, request inspection,
a fixed signature and simulated responses. They do not verify live IAM grants
or perform cloud pulls or pushes.
