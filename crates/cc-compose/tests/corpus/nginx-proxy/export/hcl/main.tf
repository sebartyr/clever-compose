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

resource "clevercloud_networkgroup" "default" {
  name = "nginx-proxy-default"
  tags = ["compose-project=nginx-proxy", "compose-network=default", "compose-spec=da5189ef58842a94fc072d48ba2e55e6"]
}

resource "clevercloud_docker" "app" {
  name               = "nginx-proxy-app"
  tags               = ["compose-service=app", "compose-spec=da5189ef58842a94fc072d48ba2e55e6"]
  region             = "par"
  smallest_flavor    = "XS"
  biggest_flavor     = "XS"
  min_instance_count = 1
  max_instance_count = 1
  networkgroups      = [
    {
      networkgroup_id = clevercloud_networkgroup.default.id
      fqdn            = "app.m.${clevercloud_networkgroup.default.id}.cc-ng.cloud"
    },
  ]
  deployment {
    repository = var.repository
    commit     = "refs/heads/clever-compose/app"
  }
}

resource "clevercloud_docker" "front" {
  name               = "nginx-proxy-front"
  tags               = ["compose-service=front", "compose-spec=da5189ef58842a94fc072d48ba2e55e6"]
  region             = "par"
  smallest_flavor    = "XS"
  biggest_flavor     = "XS"
  min_instance_count = 1
  max_instance_count = 1
  environment        = {
    CLEVER_COMPOSE_DNS_MAP = "app=${clevercloud_docker.app.id}.m.${clevercloud_networkgroup.default.id}.cc-ng.cloud"
  }
  networkgroups      = [
    {
      networkgroup_id = clevercloud_networkgroup.default.id
      fqdn            = "front.m.${clevercloud_networkgroup.default.id}.cc-ng.cloud"
    },
  ]
  deployment {
    repository = var.repository
    commit     = "refs/heads/clever-compose/front"
  }
  depends_on         = [clevercloud_docker.app]
}
