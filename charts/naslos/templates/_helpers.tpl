{{/*
Shared template helpers.

The auth/ingress values are read through these helpers rather than as
`.Values.auth.<key>`: a release installed before those sections existed (and
upgraded with `helm upgrade --reuse-values`) has no `auth`/`ingress` map at all,
and evaluating a missing key on it aborts the upgrade with
"nil pointer evaluating interface {}.<key>". `get`/`index` tolerate the missing
map. Authentication has no opt-out, so there is no `auth.disabled` helper.
*/}}
{{- define "naslos.authProxySecret" -}}
{{- $auth := get .Values "auth" -}}
{{- if $auth -}}{{ index $auth "proxySecret" | default "" }}{{- end -}}
{{- end -}}

{{- define "naslos.authProxySecretName" -}}
{{- $auth := get .Values "auth" -}}
{{- if $auth -}}{{ index $auth "proxySecretName" | default "" }}{{- end -}}
{{- end -}}

{{- define "naslos.authTraefikCIDR" -}}
{{- $auth := get .Values "auth" -}}
{{- $cidr := "" -}}
{{- if $auth -}}{{- $cidr = index $auth "traefikCIDR" | default "" -}}{{- end -}}
{{- if $cidr -}}{{ $cidr }}{{- else -}}10.244.0.0/16{{- end -}}
{{- end -}}

{{- define "naslos.agentTokenSecret" -}}
{{- $agent := get .Values "agent" -}}
{{- if $agent -}}{{ index $agent "tokenSecret" | default "" }}{{- end -}}
{{- end -}}

{{/*
The namespace the privileged workloads live in (AUDIT-M6): agent, samba, nfs and
terminal need hostNetwork/hostPath/privileged, and putting them in the same
namespace as api/ui/traefik/authelia/openldap forces that whole namespace to
PSA `privileged`. Splitting lets `naslos` drop to `baseline` while only the
second namespace stays privileged.

Defaults to "naslos-privileged" when unset, so an existing release picks it up
without a values change; set `workloadNamespace` to override (it must be a
different namespace from the release namespace for the split to mean anything).
*/}}
{{- define "naslos.workloadNamespace" -}}
{{- $v := get .Values "workloadNamespace" | default "" -}}
{{- if $v -}}{{ $v }}{{- else -}}naslos-privileged{{- end -}}
{{- end -}}

{{/*
OpenLDAP base DN and service bind DN. The suffix is deliberately independent of
`.Values.domain` (see openldap-statefulset.yaml): it is baked into the mdb
database on first boot, so tying it to the public domain would orphan accounts
on a rename.
*/}}
{{- define "naslos.openldapBaseDN" -}}
{{- $v := get .Values "openldap" | default dict -}}
{{- index $v "baseDN" | default "dc=naslos,dc=local" -}}
{{- end -}}

{{- define "naslos.openldapAutheliaBindDN" -}}
{{- $v := get .Values "openldap" | default dict -}}
{{- $bind := index $v "autheliaBindDN" | default "" -}}
{{- if $bind -}}{{ $bind }}{{- else -}}{{ printf "cn=authelia-service,ou=services,%s" (include "naslos.openldapBaseDN" .) }}{{- end -}}
{{- end -}}

{{- define "naslos.openldapBindDN" -}}
{{- $v := get .Values "openldap" | default dict -}}
{{- $bind := index $v "bindDN" | default "" -}}
{{- if $bind -}}{{ $bind }}{{- else -}}{{ printf "cn=naslos-service,ou=services,%s" (include "naslos.openldapBaseDN" .) }}{{- end -}}
{{- end -}}

{{- define "naslos.ingressEnabled" -}}
{{- $ingress := get .Values "ingress" -}}
{{- if and $ingress (index $ingress "enabled") -}}true{{- else -}}false{{- end -}}
{{- end -}}

{{/*
Render an image reference (NAS-022). A digest wins when set, because a tag is
mutable: `helm upgrade` with the same tag and `IfNotPresent` can silently keep
running old code after a retag, while `repo@sha256:...` is what was verified.
The digest may be given with or without the `sha256:` prefix.

Usage: {{ include "naslos.image" .Values.api.image }}
*/}}
{{- define "naslos.image" -}}
{{- $digest := .digest | default "" -}}
{{- if $digest -}}
{{- $normalized := $digest -}}
{{- if not (hasPrefix "sha256:" $digest) -}}
{{- $normalized = printf "sha256:%s" $digest -}}
{{- end -}}
{{- printf "%s@%s" .repository $normalized -}}
{{- else -}}
{{- printf "%s:%s" .repository (.tag | default "0.1.0") -}}
{{- end -}}
{{- end -}}


{{/*
Normalise a scalar-or-list CIDR value (networkPolicy.nodeCIDR,
networkPolicy.ingressPluginsCIDR, publicIngressCIDR, nfsClientCIDR,
netbirdCIDR, apps.localOnlyCIDR) to a JSON array. A string stays a one-element list and an empty value yields [] so
existing scalar values keep working (FR-NB-10).
*/}}
{{- define "naslos.cidrList" -}}
{{- if kindIs "slice" . -}}
{{- . | toJson -}}
{{- else if kindIs "string" . -}}
{{- if trim . -}}{{ list (trim .) | toJson }}{{- else -}}[]{{- end -}}
{{- else -}}[]{{- end -}}
{{- end -}}

{{/* The same CIDR value as a comma-separated string for API env vars. */}}
{{- define "naslos.cidrCsv" -}}
{{- join "," (include "naslos.cidrList" . | fromJsonArray) -}}
{{- end -}}
