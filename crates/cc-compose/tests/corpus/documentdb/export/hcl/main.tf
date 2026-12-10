terraform {
  required_providers {
    clevercloud = { source = "CleverCloud/clevercloud", version = "~> 3.1" }
  }
}

provider "clevercloud" {
  organisation = var.organisation
}

variable "organisation" {
  type        = string
  description = "Organisation Clever Cloud (orga_xxx ou user_xxx)"
  sensitive   = true
}

variable "repository" {
  type        = string
  description = "Dépôt git qui porte les branches clever-compose/<service> (écrites par `clever-compose export --branches`) : URL distante, ou `file:///chemin/local` (ouvert sur place par le provider)"
}

variable "addon_mongo_real_id" {
  type        = string
  description = "Id réel de l'addon `mongo` créé hors Terraform (postgresql_xxx, `clever addon list -F json | jq '.[].realId'`) : ses options n'ont pas d'attribut dans le provider"
}

resource "clevercloud_networkgroup" "default" {
  name = "documentdb-default"
  tags = ["compose-project=documentdb", "compose-network=default", "compose-spec=c8802af9104689da556fe0634010e647"]
}

resource "clevercloud_docker" "mongo_init" {
  name               = "documentdb-mongo-init"
  tags               = ["compose-service=mongo-init", "compose-spec=c8802af9104689da556fe0634010e647"]
  region             = "par"
  smallest_flavor    = "XS"
  biggest_flavor     = "XS"
  min_instance_count = 1
  max_instance_count = 1
  environment        = {
    CLEVER_COMPOSE_INIT_HASH = "965bdbffd89e76fcb0544c283a25b57e"
  }
  deployment {
    repository = var.repository
    commit     = "refs/heads/clever-compose/mongo-init"
  }
  dependencies       = [var.addon_mongo_real_id]
}

resource "clevercloud_docker" "api" {
  name               = "documentdb-api"
  tags               = ["compose-service=api", "compose-spec=c8802af9104689da556fe0634010e647"]
  region             = "par"
  smallest_flavor    = "XS"
  biggest_flavor     = "XS"
  min_instance_count = 1
  max_instance_count = 1
  environment        = {
    CLEVER_COMPOSE_DNS_MAP   = "mongo=${var.addon_mongo_real_id}.m.${clevercloud_networkgroup.default.id}.cc-ng.cloud"
    CLEVER_COMPOSE_EXPAND    = "MONGO_URL,MONGO_PASSWORD"
    DOCUMENTDB_ADDON_NG_HOST = "${var.addon_mongo_real_id}.m.${clevercloud_networkgroup.default.id}.cc-ng.cloud"
    DOCUMENTDB_ADDON_NG_PORT = "4040"
    MONGO_HOST               = "${var.addon_mongo_real_id}.m.${clevercloud_networkgroup.default.id}.cc-ng.cloud"
    MONGO_PASSWORD           = "$${POSTGRESQL_ADDON_PASSWORD}"
    MONGO_URL                = "mongodb://$${POSTGRESQL_ADDON_USER}:$${POSTGRESQL_ADDON_PASSWORD}@${var.addon_mongo_real_id}.m.${clevercloud_networkgroup.default.id}.cc-ng.cloud:4040/$${POSTGRESQL_ADDON_DB}?retryWrites=true&tls=true&tlsAllowInvalidCertificates=true"
  }
  networkgroups      = [
    {
      networkgroup_id = clevercloud_networkgroup.default.id
      fqdn            = "api.m.${clevercloud_networkgroup.default.id}.cc-ng.cloud"
    },
  ]
  deployment {
    repository = var.repository
    commit     = "refs/heads/clever-compose/api"
  }
  depends_on         = [clevercloud_docker.mongo_init]
  dependencies       = [var.addon_mongo_real_id]
}
