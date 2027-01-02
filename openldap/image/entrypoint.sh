#!/bin/bash
set -e

# Naslos OpenLDAP Entrypoint
# Handles TLS certificate generation, bootstrap, and slapd startup.

# slapd sizes its connection table from getdtablesize() (~650 bytes per file
# descriptor). The container runtime's default RLIMIT_NOFILE of 1048576 made
# an idle slapd allocate ~666 MiB of anonymous memory, which pushed the pod
# against its 1 GiB limit. An 8192-descriptor soft limit is ample for this
# single-node directory and keeps idle RSS in the low tens of MiB. Keep the
# hard limit unchanged so an operator can still raise it for a large directory.
ulimit -Sn 8192 2>/dev/null || ulimit -Sn 4096 2>/dev/null || true

SLAPD_CONFIG_DIR="/etc/ldap/slapd.d"
SLAPD_DATA_DIR="/var/lib/ldap"
CERT_DIR="/container/service/slapd/assets/certs"
LDAP_DOMAIN="${LDAP_DOMAIN:-naslos.local}"
LDAP_ORGANISATION="${LDAP_ORGANISATION:-Naslos}"
# No default (NAS-010): the manifests always supply this from the
# naslos-openldap Secret (key admin-password). A fallback of "admin" meant a
# standalone `docker run` of this image initialised the directory with a
# documented root password. R-037: the chart mounts the value as a file so it
# is not part of the process environment; the env form stays for standalone
# use.
if [ -z "${LDAP_ADMIN_PASSWORD:-}" ] && [ -n "${LDAP_ADMIN_PASSWORD_FILE:-}" ]; then
    LDAP_ADMIN_PASSWORD="$(cat "${LDAP_ADMIN_PASSWORD_FILE}")"
fi
LDAP_ADMIN_PASSWORD="${LDAP_ADMIN_PASSWORD:?LDAP_ADMIN_PASSWORD or LDAP_ADMIN_PASSWORD_FILE must be set (from the naslos-openldap Secret)}"
LDAP_TLS="${LDAP_TLS:-true}"

# Generate domain components from LDAP_DOMAIN (e.g. naslos.local -> dc=naslos,dc=local)
IFS='.' read -ra DOMAIN_PARTS <<< "$LDAP_DOMAIN"
BASE_DN=""
for part in "${DOMAIN_PARTS[@]}"; do
    if [ -z "$BASE_DN" ]; then
        BASE_DN="dc=${part}"
    else
        BASE_DN="${BASE_DN},dc=${part}"
    fi
done

# Generate TLS certificates if they don't exist
if [ ! -f "${CERT_DIR}/ldap.crt" ] || [ ! -f "${CERT_DIR}/ldap.key" ]; then
    echo "Generating TLS certificates for LDAP..."
    openssl req -x509 -newkey rsa:4096 \
        -keyout "${CERT_DIR}/ldap.key" \
        -out "${CERT_DIR}/ldap.crt" \
        -days 3650 -nodes \
        -subj "/CN=ldap.${LDAP_DOMAIN}/O=${LDAP_ORGANISATION}" \
        -addext "subjectAltName=DNS:ldap.${LDAP_DOMAIN},DNS:localhost,IP:127.0.0.1"

    # Create CA cert (self-signed in this case)
    cp "${CERT_DIR}/ldap.crt" "${CERT_DIR}/ca.crt"

    # Set permissions
    chown -R openldap:openldap "${CERT_DIR}"
    chmod 600 "${CERT_DIR}/ldap.key"
    chmod 644 "${CERT_DIR}/ldap.crt" "${CERT_DIR}/ca.crt"
fi

# Ensure data directory permissions
chown -R openldap:openldap "${SLAPD_DATA_DIR}"
chown -R openldap:openldap "${SLAPD_CONFIG_DIR}"

# Check if slapd has been initialized
if [ ! -f "${SLAPD_CONFIG_DIR}/cn=config/olcDatabase={1}mdb.ldif" ]; then
    echo "Initializing OpenLDAP configuration..."

    # Generate admin password hash using Argon2 (pw-argon2 from slapd-contrib).
    ADMIN_PW_HASH=$(slappasswd -o module-load=pw-argon2 -h "{ARGON2}" -s "${LDAP_ADMIN_PASSWORD}")

    # Create the root cn=config entry first (schemas below are added as
    # children of cn=schema,cn=config, so cn=config must exist beforehand).
    # NOTE: no olcTLSCipherSuite here — Debian's OpenLDAP uses GnuTLS, which
    # rejects OpenSSL-style cipher strings ("HIGH:!aNULL:!MD5") and makes
    # slapadd fail on the cn=config entry with an opaque error.
    cat <<EOF | slapadd -n 0 -F "${SLAPD_CONFIG_DIR}"
dn: cn=config
objectClass: olcGlobal
cn: config
olcServerID: 1
olcLogLevel: none
olcPasswordHash: {ARGON2}
olcTLSCertificateFile: ${CERT_DIR}/ldap.crt
olcTLSCertificateKeyFile: ${CERT_DIR}/ldap.key
olcTLSCACertificateFile: ${CERT_DIR}/ca.crt
olcTLSProtocolMin: 3.3
EOF

    # Load core + cosine + nis + inetorgperson schemas (in this dependency
    # order — nis depends on cosine, inetorgperson depends on cosine). A
    # fresh slapd.d (e.g. an empty PVC on first boot) has NO schema beyond
    # what we explicitly load here — unlike the image's own build-time
    # slapd.d (populated by the slapd postinst script when the image was
    # built), which already has these baked in. Without this, the
    # olcAccess ACLs below fail with 'unknown attr "shadowLastChange" in to
    # clause' because the nis schema (which defines shadowAccount
    # attributes) was never loaded into this fresh config tree.
    for schema in core cosine nis inetorgperson; do
        slapadd -n 0 -F "${SLAPD_CONFIG_DIR}" -l "/etc/ldap/schema/${schema}.ldif"
    done

    # Load the module list, database, and overlay entries via slapadd.
    # NOTE: back_mdb, memberof and refint are all loadable modules on
    # Debian's slapd — they must be loaded via an explicit cn=module{0}
    # entry before any entry that uses their schema/config attributes, or
    # slapadd fails with "str2ad(...): attribute type undefined" (e.g.
    # olcDbIndex for mdb, or olcMemberOfDangling for the memberof overlay).
    # NOTE 2: LDIF continuation ("folded") lines need TWO leading spaces, not
    # one — RFC 2849 strips exactly one leading space/tab as the fold
    # indicator, so a single leading space collapses into the previous line
    # with no separator (e.g. "shadowLastChange" + "by ..." glue into
    # "shadowLastChangeby ...", which slapadd then rejects as an unknown
    # attribute).
    cat <<EOF | slapadd -n 0 -F "${SLAPD_CONFIG_DIR}"
dn: cn=module{0},cn=config
objectClass: olcModuleList
cn: module{0}
olcModulePath: /usr/lib/ldap
olcModuleLoad: back_mdb
olcModuleLoad: memberof
olcModuleLoad: refint
olcModuleLoad: pw-argon2

dn: olcDatabase={0}config,cn=config
objectClass: olcDatabaseConfig
olcDatabase: {0}config
olcAccess: {0}to * by dn.exact=gidNumber=0+uidNumber=0,cn=peercred,cn=external,cn=auth manage by * none
olcRootDN: cn=admin,cn=config
olcRootPW: ${ADMIN_PW_HASH}

dn: olcDatabase={1}mdb,cn=config
objectClass: olcDatabaseConfig
objectClass: olcMdbConfig
olcDatabase: {1}mdb
olcDbDirectory: ${SLAPD_DATA_DIR}
olcSuffix: ${BASE_DN}
olcRootDN: cn=admin,${BASE_DN}
olcRootPW: ${ADMIN_PW_HASH}
olcAccess: {0}to attrs=userPassword,shadowLastChange
  by dn="cn=admin,${BASE_DN}" write
  by dn="cn=naslos-service,ou=services,${BASE_DN}" write
  by dn="cn=authelia-service,ou=services,${BASE_DN}" auth
  by self write
  by anonymous auth
  by * none
olcAccess: {1}to dn.base="" by * read
olcAccess: {2}to *
  by dn="cn=admin,${BASE_DN}" write
  by dn="cn=naslos-service,ou=services,${BASE_DN}" write
  by dn="cn=authelia-service,ou=services,${BASE_DN}" read
  by users read
  by * none
# R-010: cn=authelia-service is read/auth only. It never appears in a "write"
# clause, so an Authelia compromise cannot change groups or passwords.
olcDbIndex: objectClass eq
olcDbIndex: cn,uid eq
olcDbIndex: mail eq
olcDbIndex: entryUUID eq
# NOTE: no "olcDbIndex: memberOf eq" here on purpose — the memberOf
# attribute type is only registered once the memberof overlay module
# (added below) is loaded, so indexing it in this same slapadd pass fails
# with "str2ad(olcDbIndex): attribute type undefined" / "could not parse
# entry". The overlay still populates/queries memberOf correctly without
# an index; add one later via ldapmodify on cn=config if desired.
olcDbMaxsize: 1073741824

dn: olcOverlay={0}memberof,olcDatabase={1}mdb,cn=config
objectClass: olcConfig
objectClass: olcMemberOf
objectClass: olcOverlayConfig
olcOverlay: {0}memberof
olcMemberOfDangling: ignore
olcMemberOfRefInt: TRUE
olcMemberOfGroupOC: groupOfNames
olcMemberOfMemberAD: member
olcMemberOfMemberOfAD: memberOf

dn: olcOverlay={1}refint,olcDatabase={1}mdb,cn=config
objectClass: olcConfig
objectClass: olcOverlayConfig
objectClass: olcRefintConfig
olcOverlay: {1}refint
olcRefintAttribute: memberof member manager owner seealso
EOF

    chown -R openldap:openldap "${SLAPD_CONFIG_DIR}"

    echo "Loading bootstrap data..."
    # Load bootstrap LDIF files
    for f in /container/service/slapd/assets/config/bootstrap/*.ldif; do
        if [ -f "$f" ]; then
            slapadd -n 1 -l "$f" -F "${SLAPD_CONFIG_DIR}" 2>/dev/null || \
            ldapadd -Y EXTERNAL -H ldapi:/// -f "$f" 2>/dev/null || true
        fi
    done

    chown -R openldap:openldap "${SLAPD_CONFIG_DIR}"
    chown -R openldap:openldap "${SLAPD_DATA_DIR}"
fi

# R-010 upgrade path: the ACL is written only when the directory is first
# initialised, so an existing directory keeps its old olcAccess. The
# cn=authelia-service entry then exists but cannot bind, and Authelia
# crashloops forever. Reconcile the ACL on every start, before the pod is
# declared ready. A fresh directory already has the clauses and is untouched.
ensure_authelia_acl() {
    local current
    current="$(ldapsearch -H ldapi:/// -Y EXTERNAL -o nettimeout=1 \
        -b 'olcDatabase={1}mdb,cn=config' -s base olcAccess 2>/dev/null || true)"
    case "$current" in
        *authelia-service*) return 0 ;;
    esac
    echo "Adding the read-only Authelia bind ACL to the existing directory..."
    ldapmodify -Y EXTERNAL -H ldapi:/// >/dev/null <<EOF
dn: olcDatabase={1}mdb,cn=config
changetype: modify
replace: olcAccess
olcAccess: {0}to attrs=userPassword,shadowLastChange
  by dn="cn=admin,${BASE_DN}" write
  by dn="cn=naslos-service,ou=services,${BASE_DN}" write
  by dn="cn=authelia-service,ou=services,${BASE_DN}" auth
  by self write
  by anonymous auth
  by * none
olcAccess: {1}to dn.base="" by * read
olcAccess: {2}to *
  by dn="cn=admin,${BASE_DN}" write
  by dn="cn=naslos-service,ou=services,${BASE_DN}" write
  by dn="cn=authelia-service,ou=services,${BASE_DN}" read
  by users read
  by * none
EOF
}

# Upgrade path: enable pw-argon2 and olcPasswordHash={ARGON2} on existing
# directories initialised under legacy {SSHA}. Existing {SSHA} hashes keep
# authenticating transparently while every new or rotated password (RFC 3062
# PasswordModify) is hashed with Argon2.
ensure_argon2_password_hash() {
    local mods hash
    mods="$(ldapsearch -H ldapi:/// -Y EXTERNAL -o nettimeout=1 \
        -b 'cn=module{0},cn=config' -s base '(objectClass=*)' olcModuleLoad 2>/dev/null || true)"
    case "$mods" in
        *pw-argon2*) ;;
        *)
            echo "Loading pw-argon2 module into existing OpenLDAP directory..."
            ldapmodify -Y EXTERNAL -H ldapi:/// >/dev/null <<EOF
dn: cn=module{0},cn=config
changetype: modify
add: olcModuleLoad
olcModuleLoad: pw-argon2
EOF
            ;;
    esac
    hash="$(ldapsearch -H ldapi:/// -Y EXTERNAL -o nettimeout=1 \
        -b 'cn=config' -s base '(objectClass=*)' olcPasswordHash 2>/dev/null || true)"
    case "$hash" in
        *"{ARGON2}"*) return 0 ;;
    esac
    echo "Setting olcPasswordHash to {ARGON2} on existing OpenLDAP directory..."
    ldapmodify -Y EXTERNAL -H ldapi:/// >/dev/null <<EOF
dn: cn=config
changetype: modify
replace: olcPasswordHash
olcPasswordHash: {ARGON2}
EOF
}

echo "Starting slapd..."
"$@" &
slapd_pid=$!
term() {
    kill -TERM "$slapd_pid" 2>/dev/null || true
    wait "$slapd_pid" 2>/dev/null || true
    exit 0
}
trap term TERM INT
# Root over the local LDAPI socket has manage on cn=config (peercred).
for _ in $(seq 1 100); do
    if ldapsearch -H ldapi:/// -Y EXTERNAL -o nettimeout=1 \
        -b 'olcDatabase={1}mdb,cn=config' -s base olcDatabase >/dev/null 2>&1; then
        break
    fi
    sleep 0.2
done
ensure_authelia_acl
ensure_argon2_password_hash
wait "$slapd_pid"
