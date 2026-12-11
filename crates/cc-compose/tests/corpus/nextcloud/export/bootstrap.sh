#!/usr/bin/env bash
# Bootstrap généré par clever-compose pour le projet `nextcloud` (spec a8756149457c4f7cfba9e5a2388e71c4).
# À usage unique : ce script crée les ressources, il ne les réconcilie pas.
# Les dépôts synthétiques sont attendus dans ./repos/<service> (export).
set -euo pipefail
ORG="${CLEVER_COMPOSE_ORG:?organisation Clever Cloud requise (orga_xxx ou user_xxx)}"
cd "$(dirname "$0")"

# Network groups (un par réseau Compose)
clever features enable ng >/dev/null 2>&1 || true
clever ng create 'nextcloud-default' -o "$ORG" --tags 'compose-project=nextcloud,compose-network=default,compose-spec=a8756149457c4f7cfba9e5a2388e71c4'
NG_default="$(clever ng get 'nextcloud-default' -o "$ORG" -F json | jq -r .id)"

# Addons managés (facturés selon le plan)
clever addon create 'postgresql-addon' 'nextcloud-db' --plan 'xxs_sml' --region 'par' --addon-version '17' -o "$ORG"
ADDON_db="$(clever addon list -o "$ORG" -F json | jq -r --arg n 'nextcloud-db' '.[] | select(.name == $n) | .addonId')"
ADDON_REAL_db="$(clever addon list -o "$ORG" -F json | jq -r --arg n 'nextcloud-db' '.[] | select(.name == $n) | .realId')"

# Applications, créées sans déploiement
APP_nc="$(clever create -t docker 'nextcloud-nc' -o "$ORG" -r 'par' -F json | jq -r .id)"
clever scale --app "$APP_nc" --min-flavor 'XS' --max-flavor 'XS' --min-instances 1 --max-instances 1
# tag : compose-project=nextcloud
# tag : compose-service=nc
# tag : compose-spec=a8756149457c4f7cfba9e5a2388e71c4

# Liaisons aux network groups
clever ng link "$APP_nc" 'nextcloud-default' -o "$ORG"
clever ng link "$ADDON_REAL_db" 'nextcloud-default' -o "$ORG"

# Liaisons aux addons (injection de leurs variables)
clever service link-addon "$ADDON_db" --app "$APP_nc"

# Variables d'environnement (les FQDN des membres sont connus dès la création)
clever env set --app "$APP_nc" 'CLEVER_COMPOSE_DNS_MAP' 'db='"${ADDON_REAL_db}.m.${NG_default}.cc-ng.cloud"
clever env set --app "$APP_nc" 'CLEVER_COMPOSE_EXPAND' 'POSTGRES_PASSWORD,POSTGRES_DB,POSTGRES_USER'
clever env set --app "$APP_nc" 'POSTGRESQL_ADDON_NG_HOST' "${ADDON_REAL_db}.m.${NG_default}.cc-ng.cloud"
clever env set --app "$APP_nc" 'POSTGRESQL_ADDON_NG_PORT' '8080'
clever env set --app "$APP_nc" 'POSTGRES_DB' '${POSTGRESQL_ADDON_DB}'
clever env set --app "$APP_nc" 'POSTGRES_HOST' "${ADDON_REAL_db}.m.${NG_default}.cc-ng.cloud"
clever env set --app "$APP_nc" 'POSTGRES_PASSWORD' '${POSTGRESQL_ADDON_PASSWORD}'
clever env set --app "$APP_nc" 'POSTGRES_USER' '${POSTGRESQL_ADDON_USER}'

# Déploiements, dans l'ordre topologique (dépôts synthétiques exportés)
(
  cd repos/'nc'
  [ -d .git ] || git init -q -b main
  git add -A
  git -c user.name=clever-compose -c user.email=clever-compose@localhost commit -q --allow-empty -m 'clever-compose'
  clever deploy --app "$APP_nc"
)
