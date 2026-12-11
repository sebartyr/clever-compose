# clever-compose

Document racine du projet, à lire intégralement au début de chaque session.
Il remplace le prompt de cadrage initial (13 sections, 5 phases), dont les
cinq phases ont été passées et vérifiées sur la plateforme le 13/09/2026. Ce
qui était hypothèse est devenu fait ; ce qui reste ouvert est listé en fin
de document. L'historique détaillé des décisions, par phase, est dans
`summary.md`, à mettre à jour à chaque changement de comportement.

---

## 1. Objectif

Un outil qui prend un `docker compose` et le fait tourner sur Clever Cloud,
chaque service devenant une application Docker distincte. Deux promesses :

1. **Transparence.** `clever-compose up` déploie sans que l'utilisateur ait à
   réécrire son compose ni à comprendre les spécificités de la plateforme.
2. **Sortie réversible.** L'outil émet la traduction en Terraform et en
   script clever-tools, pour que l'utilisateur puisse reprendre la main.

Non-objectif : reproduire toute la spécification Compose. Une bonne part des
clés est refusée avec un diagnostic clair plutôt qu'approximée.

---

## 2. Règles de travail (ne se rediscutent pas sans nouvelle source)

- **Indépendant de la CLI clever.** L'outil final n'appelle jamais `clever`
  en sous-processus et ne lit jamais `~/.config/clever-cloud/clever-tools.json`.
  Identifiants : `CLEVER_COMPOSE_API_TOKEN` (bearer), `CLEVER_TOKEN` + `CLEVER_SECRET`
  (OAuth 1.0), ou `clever-compose login` (`auth.rs` : danse OAuth 1.0
  avec callback local `127.0.0.1:<port>` ; jetons dans
  `~/.config/clever-cloud/clever-compose.json`, notre fichier dans leur
  répertoire). Consumer **de clever-compose embarqué** (`auth.rs`,
  `DEFAULT_CONSUMER_*`, base URL `http://127.0.0.1:8080/` ; décision du
  17/09/2026, comme clever-tools embarque le sien), toujours remplacé par
  `CLEVER_CONSUMER_KEY`/`CLEVER_CONSUMER_SECRET` si présents. **La CLI se
  suffit à elle-même** : aucune exécution via un serveur distant (retirée
  le 17/09/2026) ; seul le front peut viser une API ailleurs
  (`VITE_API_URL`). La CLI clever sert seulement aux tests manuels et au
  ménage.
- **Le plan intermédiaire est le contrat.** Toute évolution qui le touche se
  discute avant d'être codée (les ajouts additifs avec valeur par défaut
  absente du JSON sont tolérés, et signalés).
- **Aucune clé Compose n'est approximée.** Traduite fidèlement, ou
  diagnostic avec chemin et position dans le fichier source. L'entre-deux est
  interdit.
- **Jamais de rabattement silencieux** : version d'addon, plan, flavor,
  réseau. Un écart entre demandé et servi produit un diagnostic qui nomme les
  sorties possibles.
- **Choix explicites plutôt que défauts** (décision du propriétaire) : quand
  une alternative existe (découpage réseau, exécution locale ou tâche,
  autoscaling), l'outil demande le choix dans `x-clever` par un diagnostic
  bloquant, ou l'annonce par un avertissement, plutôt que de décider seul.
- **Vérifier la source ou tester, jamais un souvenir.** Sources locales :
  `~/axo` (API, `crates/api/networkgroup`), `~/ovd` (ancienne API),
  `~/rubydeployer` (déployeur), `~/supernova` (hyperviseur),
  `~/cc-compose/compose` (Docker Compose, compose-go dans `~/go/pkg/mod`),
  `~/cc-compose/clevercloud-sdk-rust` (SDK), `../terraform-provider-clevercloud`
  (à côté de ce dépôt, lu au tag de la version épinglée).
- **Ce qui est fetché ou dérivé ne se code pas en dur, se relit** : schéma
  du provider Terraform, catalogue des addons, flavors, config des images
  (`data/PROVENANCE.md` dit d'où vient chaque fichier et comment le régénérer).
- **La compatibilité Terraform suit le provider.** L'export s'aligne sur le
  provider publié (version épinglée dans `data/PROVENANCE.md`). À chaque
  version : régénérer le schéma, relire `deployment`, `networkgroups`,
  `dependencies` dans ses sources, relancer `terraform validate`. Ce que le
  provider ne sait pas faire reste un avertissement d'export et une PR côté
  provider, jamais une invention ici.
- **Les manques du SDK Rust se contribuent par PR** ; en attendant, appel
  direct avec le même client signé, derrière le trait `Platform`.
- **Pas de CI GitHub Actions** (coût). Les tests se lancent en local.
- **Hôte direct des addons** (sans proxy) : jamais proposé. Un addon se
  joint par le network group (défaut, décision du 16/09/2026) ou par son
  hôte public (`x-clever.private: false`).
- Réponses en français ; commits avec le trailer de co-signature.

---

## 3. Architecture : un compilateur, pas un runtime

Le compose est parsé, normalisé, puis traduit en un **plan** (représentation
intermédiaire typée, `crates/cc-compose-model/src/plan.rs`). Trois backends :

- l'**exécuteur** (`exec/`), qui applique le plan via l'API ;
- l'**émetteur Terraform** (`emit/terraform.rs` JSON natif, `emit/hcl.rs`
  rendu lisible depuis la même structure) ;
- l'**émetteur shell** (`emit/script.rs`, bootstrap clever-tools à usage
  unique, non idempotent par nature).

L'équivalence est testée : l'exécuteur et `terraform apply` produisent les
mêmes commits déployés (vérifié en réel).

### Crates

- `cc-compose-model` : plan, config du shim, types partagés. Dépendances
  frugales, le shim en hérite.
- `cc-compose-shim` : binaire statique musl, PID 1 du conteneur, profil
  `shim` (`panic = "abort"`, LTO, `opt-level = "z"`). Compilé par le
  `build.rs` de la CLI (`cargo build -p cc-compose-shim --profile shim
  --target x86_64-unknown-linux-musl --target-dir target/shim-build`,
  répertoire séparé pour éviter le verrou du build en cours ; relancé sur
  changement de ses sources, de `cc-compose-model` ou de `Cargo.lock` ;
  lié par `rust-lld` et les crt musl de rustup, jamais par le `cc` de
  l'hôte, pour bâtir depuis macOS : seul `rustup target add
  x86_64-unknown-linux-musl` est requis, décision du 18/09/2026) et
  embarqué par `include_bytes!` (`CLEVER_COMPOSE_SHIM_BIN` au build ou `CLEVER_COMPOSE_SHIM_PATH`
  à l'exécution pour en charger un autre). `default-members` limite
  `cargo build` à la CLI (décision du 16/09/2026).
- `cc-compose` : parsing (`compose/`), plan (`plan/`), exécuteur (`exec/`),
  émetteurs (`emit/`), CLI (`main.rs`), interface web (`src/web/` : serveur
  axum, API JSON + SSE qui appellent les mêmes fonctions que la CLI, projets
  locaux et archives ; **pas de session serveur** : chaque client envoie
  ses jetons à chaque requête (`X-CC-Token`/`X-CC-Secret` issus de la
  danse du serveur, ou `X-CC-Api-Token`, extracteur `Client`), validés chez Clever Cloud par
  `State::api_for` (cache 5 min), repli sur les identifiants du serveur
  pour un client sans jetons seulement pour une **requête du poste**
  (`Client::from_host` : pair loopback, sans en-tête de proxy ; un reverse
  proxy vers loopback ne les reçoit pas) ; middleware `same_site`
  (anti-CSRF/rebinding : `Host` admis, `Origin`/`Sec-Fetch-Site` sur les
  méthodes mutantes) ; un projet **déposé** (archive, assets rapatriés,
  client à jetons) est chargé avec `confine: true` : aucun fichier hors de
  son répertoire (`env_file`, `secrets`, `include`, bind, `~`…) ; projets locaux
  par propriétaire (`Locals`, id Clever Cloud), répertoire du poste et
  **exécution locale des tâches** (`run: local`, `seed --local`)
  réservés à l'usage local : `--local-exec auto|on|off` (`auto` : refusée
  dès qu'un indice de publication existe, `local_exec_policy`) **et** par
  requête pair loopback, aucun en-tête de proxy, aucun jeton propre
  (`local_execution_allowed`, tests de route dans `web/api.rs` ; issue
  #12) ; connexion par
  **arrêt** : premier Ctrl-C → plus aucune opération longue acceptée
  (`State::begin_operation`), attente de celles en cours, second Ctrl-C
  forcé (18/09/2026) ; `Registry` lâche son runtime par
  `shutdown_background` (sinon panic à l'arrêt) ; connexion par
  `POST /api/session/login` (request token, callback du serveur) :
  navigateur → jetons dans le fragment de l'URL de retour ; jetons gardés
  en sessionStorage ; sans jetons
  valides, l'interface n'affiche que l'écran de connexion ; front Vue 3 + `@clevercloud/components` dans `web/` à la
  racine, **SFC TypeScript** (`src/App.vue`, `src/components/*.vue`,
  `api.ts`, `graph.ts`, `types.ts` pour les formes de l'API ; `cc-*` sont
  des web components, `isCustomElement` dans `vite.config.ts`) ; bâti par
  Vite depuis `build.rs` (feature `ui`, `npm ci` + `npm run build` =
  `vue-tsc --noEmit` puis `vite build`, `CLEVER_COMPOSE_UI_DIST` pour un
  build déjà fait) et embarqué en `web/dist` ; plus de mode CDN ni de
  templates en chaînes, décisions du 17/09/2026 ; CSP sans `unsafe-eval`).
  Assets (`exec/assets.rs`) : bucket Cellar fourni par l'utilisateur
  (`CLEVER_COMPOSE_ASSETS_BUCKET` + `CELLAR_ADDON_*`), un préfixe
  `<propriétaire>/<projet>/` (lecture authentifiée, sous l'organisation du
  client ; fichiers `secrets.*.file` jamais poussés) ; pour les
  **assets**, l'outil ne crée ni addon ni bucket (décision du 16/09/2026).
  Un Cellar **déclaré par l'utilisateur** (`x-clever.cellar`, 18/09/2026)
  est une ressource du plan comme un PostgreSQL : addon retrouvé par son
  nom ou créé, buckets créés s'ils manquent (S3 `CreateBucket`, jamais
  supprimés par `up`), lié aux services qui le déclarent.

Architecture figée à amd64.

### Plan intermédiaire

`Plan { project, spec_hash, resources }`, ressources : `App` (service ou
tâche), `Addon`, `NetworkGroup`, `Membership`, `Redirection`, `Domain`.
Références symboliques (`MemberFqdn`, `AddonEnv`, `Secret`) dans les
templates d'environnement, jamais de valeur résolue ni de secret littéral.
Séparation entre l'**intrinsèque à l'image** (entrypoint, cmd, user, ports,
lus sur le registre) et le **topologique** (table DNS, secrets, addons), ce
qui rend `up` idempotent. `App.run` (`platform` | `local`) dit si une tâche
s'exécute sur la plateforme ou depuis le poste.

---

## 4. Faits plateforme (vérifiés, phase 0 et suivantes)

- Mode réseau : ports par défaut → `--net host`. **Ne jamais définir
  `CC_DOCKER_EXPOSED_HTTP_PORT` ni `CC_MOUNT_DOCKER_SOCKET`** (bascule en port
  mapping, casse la joignabilité dans le network group). Le shim relaie 8080
  vers le port réel ; TCP et UDP entrent par 4040.
- Le déployeur fait un GET HTTP sur 8080 et accepte 200 à 500 (2xx avec
  `CC_HEALTH_CHECK_PATH`). Tout conteneur doit répondre en HTTP sur 8080,
  worker et tâche compris : le shim porte un répondeur de santé. Il
  n'impose jamais son écoute : une image qui sert elle-même 8080 sans
  `x-clever.http_port` le garde (sonde locale pendant 3 s une fois le port
  réel joignable, et `EADDRINUSE` au bind, `relay.rs`, 01/10/2026).
- La plateforme n'expanse pas les variables entre elles : le shim expanse
  celles listées dans `CLEVER_COMPOSE_EXPAND` au démarrage (identifiants d'addon
  jamais dupliqués dans la configuration ni dans l'export). Dans ces
  variables, `$$` vaut un `$` littéral : `resolve` et les deux exports
  doublent les `$` des littéraux et des secrets (11/12/2026).
- Network groups : le nom d'un membre est imposé et déterministe,
  `<app_id>.m.<ng_id>.cc-ng.cloud`, A par peer, TTL 30, liaison à chaud sans
  redémarrage, résolution depuis le conteneur via le résolveur de la VM,
  `resolv.conf` réécrivable en place seulement. Le `domainName` posé par
  l'API est stocké mais **non résolu** (ovd#863, axo#3168) : d'où le stub DNS
  du shim (127.0.0.153, table `CLEVER_COMPOSE_DNS_MAP` dans l'environnement, pas
  dans l'image).
- Pas de volume persistant sur le runtime Docker : un service stateful
  devient un addon ou reste éphémère sur choix explicite.
- Toutes les variables sont passées en `--build-arg`.
- Une Clever Task est une application avec `instanceLifetime: TASK` : le
  déploiement réussit quand la commande finit en 0.
- Un **plan d'addon partagé** (`dev`) sert la version de son cluster quelle
  que soit la version demandée (PostgreSQL 15 en par/mtl, MySQL 8.0 en par) :
  refus `addon-version-shared` avec les sorties (`x-clever.version` ou plan
  dédié). MongoDB n'existe qu'en 4.0.3, Redis en 8.10.1.
- **DocumentDB** : option `documentdb=true` d'un PostgreSQL dédié 17+
  (créée via `options` de l'API, pas dans le provider Terraform) ; endpoint
  compatible MongoDB 7.0 (`DOCUMENTDB_ADDON_{HOST,PORT,URI}`, user/password/db
  de `POSTGRESQL_ADDON_*`, TLS imposé avec certificat non public :
  `tls=true&tlsAllowInvalidCertificates=true`) ; l'URI apparaît quelques
  secondes après la création (l'exécuteur attend). Un `mongo` 5+ ou sans tag
  y va par défaut, un `mongo:4.x` vers l'addon MongoDB.
- Addon Elasticsearch : hôte nu servi en HTTPS seul, `ES_ADDON_URI` embarque
  les identifiants.
- **Addon membre d'un network group** : déclaré avec son **id réel**
  (`postgresql_xxx`, pas `addon_xxx`, sinon pas de peer), kind `addon` ;
  joignable sur `<realId>.m.<ng>.cc-ng.cloud` avec les identifiants de la
  liaison, sur le port interne du service (`rubydeployer/src/deploytypes/*.rb`,
  vérifié le 16/09/2026) : **8080** pour PostgreSQL, MySQL, Redis, MongoDB
  et Elasticsearch, **4040** pour la gateway DocumentDB (TLS ; 8080 est
  PostgreSQL). **Le trafic HTTP dans un network group est sans TLS**
  (propriétaire, 16/09/2026 ; le tunnel WireGuard chiffre déjà) : ES y est
  en `http://`, le HTTPS n'existe qu'au proxy public ; les URL entre
  services gardent leur schéma `http://`. Seule exception constatée : la
  gateway DocumentDB, qui impose TLS partout.
  Un plan partagé n'a pas d'instance donc pas de peer : en privé le plan
  par défaut est le moins cher dédié. L'instance d'un addon dédié met des
  minutes à rejoindre le groupe : `up` attend son peer avant de déployer
  les consommateurs, et retente un déploiement en échec. Les redirections UDP ne
  sont pas disponibles nativement pour le moment.
- Les images Redis, Valkey et Elasticsearch n'ont aucun mécanisme
  `/docker-entrypoint-initdb.d` : montage refusé, reprise par `seed`.

---

## 5. Mapping Compose vers Clever Cloud

| Compose | Traduction |
|---|---|
| `image:` | dépôt synthétique `FROM image` + shim ; registre privé = identifiants du poste pour l'hôte (`CC_DOCKER_LOGIN_*`, variables sensibles en Terraform) |
| `build:` | contexte poussé, Dockerfile prolongé (`Dockerfile.cc`, `CC_DOCKERFILE`) |
| `ports:` | premier port HTTP relayé sur 8080 ; un port TCP ou UDP en redirection (4040) ; `port-assumed-http` sinon `x-clever.protocol` |
| `expose:` | sans objet dans le groupe |
| `environment`, `env_file`, `secrets` | variables ; noms de services réécrits en FQDN de membre ; secrets matérialisés par le shim |
| `depends_on` | ordre de déploiement ; `service_completed_successfully` → tâche |
| `healthcheck` HTTP | `CC_HEALTH_CHECK_PATH` ; sinon ignoré avec avertissement |
| `deploy.replicas`, `resources.limits.{memory,cpus}` | instances fixes (`replicas-fixed` : pas d'autoscaling sans `x-clever`), plus petite flavor couvrant mémoire et vCPU |
| réseaux | network groups selon `x-clever.network_groups` (exigé dès deux réseaux) |
| postgres, mysql/mariadb, redis/valkey, mongo, elasticsearch | addon managé (coût annoncé, `--yes` au `up`), identifiants expansés par le shim ; scripts d'init rejoués par une tâche (PG, MySQL, Mongo) ; `seed` pour tous |
| volumes nommés, bind de répertoire | refus (`volume-unsupported`, `bind-directory`) sauf `--allow-ephemeral` / `x-clever.ephemeral: true` → `volume-ephemeral` (rien copié, données perdues au redéploiement ; décision du 18/09/2026). Un chemin de bind **absent** du poste est le même cas qu'un répertoire vide (`create_host_path` vaut `true` par défaut : le démon le créerait vide ; 14/10/2026) ; `bind-missing` ne reste une erreur dure que sous `create_host_path: false` |
| `privileged`, `cap_add`, `devices`, `network_mode`, `sysctls`… | refus avec diagnostic |

### Extension `x-clever`

Niveau service : `region`, `flavor` (ou `min_flavor`/`max_flavor` :
scaling vertical), `min_instances`/`max_instances` (horizontal),
`build_flavor` (instance de build dédiée, aussi au niveau projet, sinon
`--build-flavor` ; `disabled` pour s'en passer ; aucune par défaut ; le
servi est relu après création ou mise à jour, l'API ignorant sans erreur
une flavor inconnue), `task`,
`http_port`, `protocol`, `domains`, `ephemeral`, `plan`, `version`,
`tcp_namespace`, `engine` (`documentdb` | `mongodb`), `init` (`task` par
défaut, `local`), `private` (vrai par défaut : addon membre du groupe ;
`false` : hôte public), `dialect` (image custom ou `build:` à traiter
comme `postgres`, `mysql`, `redis`… : substituée par l'addon),
`environment` (variables imposées sur Clever Cloud, qui l'emportent sur
toute règle ; références `{{service.rôle}}`, rôles `host`, `port`,
`user`, `password`, `database`, `uri` d'un addon, `host` d'un service du
même groupe ; `${VAR}` reste l'interpolation Compose depuis le `.env`,
faite avant que l'outil ne lise le fichier). Reconnaissance des images et
lecture de leurs identifiants par `data/addon-images.json` (dialectes,
provenance dans `data/PROVENANCE.md`) ; sinon corrélation par égalité de
valeur (décision du 18/09/2026). Un addon privé joint par le groupe
injecte `<PRÉFIXE>_NG_HOST`/`_NG_PORT` (FQDN de membre, port du groupe) à
côté des variables de la liaison, sauf deux addons du même fournisseur
(`addon-ng-vars-collision`). Niveau projet : `network_groups` (`per-network` | `single` |
`none`), `cellar` (`{ <nom>: { buckets: [...], name?: <addon existant> } }`) ;
niveau service : `cellar: [<nom>...]` (liaison, `CELLAR_ADDON_*` +
`CELLAR_ADDON_BUCKET`, références `{{n.host}}`, `{{n.key_id}}`,
`{{n.key_secret}}`, `{{n.bucket}}` / `{{n.bucket.<b>}}`). Un Cellar
`name:` explicite est `external` : lié, jamais supprimé par `down`
(pas au nom du projet) ; en Terraform, variable `addon_<n>_id`. Les clés `x-*` sont ignorées par Compose : le fichier reste
utilisable en local.

### Diagnostics à connaître

`addon-substitution`, `addon-version-unavailable`, `addon-version-shared`,
`addon-version-ambiguous`, `addon-init-task`, `addon-init-local`,
`addon-init-scripts`, `addon-tuning-args`, `addon-multiple-databases`,
`addon-credential-ambiguous` (même valeur chez plusieurs addons : valeurs
distinctes ou `x-clever.environment`, jamais le premier venu),
`addon-ng-vars-collision`, `environment-override-invalid`,
`cellar-addon`, `cellar-unknown`, `cellar-multiple`, `cellar-name-conflict`,
`cellar-bucket-name`, `terraform-addon-existing`,
`interpolation-unset` (variable `${X}` absente : chaîne vide, comme Compose
qui avertit aussi ; `.env` à côté du compose ou `--env-file`),
`addon-no-superuser`, `addon-connections`, `addon-documentdb-shared`,
`addon-documentdb-version`, `terraform-addon-options`, `addon-private-shared`,
`addon-private-port`, `addon-private-unreachable`, `addon-private-unverified`,
`network-groups-unspecified`, `network-groups-merged`, `service-unreachable`,
`proxy-resolver`, `port-assumed-http`, `redirection-tcp-multiple`,
`replicas-fixed`, `resources-capped`, `terraform-task`, `terraform-udp`,
`terraform-dependency-es`,
`secret-name-collision`, `addon-init-name-conflict`, `port-8080-not-http`,
`addon-public-port`, `include-too-deep`, `extends-too-deep`,
`export-ident-collision`, `export-service-path`, `export-branch-ignored`,
`export-origin-credentials`, `script-registry`, `script-secret-variable`
(revue du 11/12/2026),
`path-outside-project`, `secret-environment-confined` (projet déposé sur
un serveur : `Options::confine`, aucun fichier lu hors de son répertoire,
aucune variable d'environnement ni identifiant Docker du serveur,
`tests/confine.rs`).

---

## 6. Exécuteur

Sans état local : apps nommées `<projet>-<service>`, tags `compose-project`,
`compose-service`, `compose-spec`. Seul l'espace `compose-*` est géré : un
tag posé par l'utilisateur survit au `up` (`reconcile::merge_tags`,
18/09/2026). Même principe pour l'environnement : `CLEVER_COMPOSE_MANAGED`
liste les variables posées par l'outil ; au `up` suivant, seules celles-là
sont retirées si le compose ne les pose plus, une variable ajoutée dans la
console survit (`reconcile::merge_env`, 18/09/2026). L'état se reconstruit depuis l'API
(`exec/inspect::discover`), ce qui sert à `up`, `down`, `ps`, `logs`.

Ordre du `up` : addons, groupes, apps sans déploiement, liaisons, variables
(FQDN calculés), redirections, domaines, puis dépôts synthétiques (git2,
commits **empilés sur le `master` distant**, récupéré avant d'être étendu :
contenu déterministe mais date réelle, l'arbre décide du push (sauté si le
commit distant porte déjà cet arbre), avance rapide sans force, un refus dit
que le distant a bougé : `git::publish` reprend alors son nouveau head
(trois tentatives), aucun push forcé, aucun repli — le dépôt d'une
application est clonable, le déployeur le clone lui-même
(`clone-app.sh`), donc un échec de récupération est propagé ; décision du
14/10/2026) et
déploiements **en parallèle** (30/09/2026) : chacun part dès que les
applications de son `depends_on` sont déployées, au plus `--parallel N`
(4 par défaut, `1` = séquentiel) ; après un échec plus rien ne part, ceux
en cours vont au bout (`reconcile::schedule`). Une tâche `run: local` est
exécutée depuis le poste à son tour, seule (Docker si le démon répond,
sinon le client du poste).

**Écarts plateforme / compose** (`exec/drift.rs`, 30/09/2026) : scaling,
build dédié, plan d'addon et variables ajoutées hors compose sont comparés
au plan. `up` les nomme (ce qu'il écrase, ce qu'il garde) ; `pull-config`
(CLI) et l'onglet « Écarts » (UI, `GET`/`POST /api/local/{id}/drift`) les
reprennent dans `x-clever` du fichier principal, sur choix explicite. Une
variable est reprise **sans sa valeur** : `NOM: "${NOM:?…}"` dans
`x-clever.environment`, à renseigner dans `.env` (sans elle le plan est
refusé au lieu d'écraser la valeur de la console par du vide). Un plan
d'addon repris met le compose d'accord avec l'existant (pas de migration).

`down` supprime par nom et tag ; les addons seulement avec `--yes` ; les apps
sans tag (créées par Terraform) sont laissées à `terraform destroy`. Les
addons portent aussi `compose-project=` (route `…/addons/{id}/tags`), posé
par `up` à leur création seulement (jamais sur un Cellar `external`) : un
addon au préfixe du projet sans ce tag (autre projet, créé à la main ou
avant le 11/12/2026) n'est jamais supprimé, l'utilisateur ajoute le tag s'il
le veut.

---

## 7. Exports

Terraform : `main.tf.json` (validé) et `hcl/main.tf` rendu depuis la même
structure. Cellar : `clevercloud_cellar` (nom seul) et
`clevercloud_cellar_bucket` (`id` = nom du bucket, `cellar_id`). Chaque application reçoit `networkgroups` (`fqdn` alias
`<service>.m.<ng>.cc-ng.cloud`, validé par le provider contre `cc-ng.cloud`),
`deployment { repository = var.repository, commit = "refs/heads/clever-compose/<service>" }`
(`repository` accepte `file://` : dépôt local ouvert sur place),
`dependencies` vers les ids d'addons, `tags` avec `compose-service=` et
`compose-spec=` mais **jamais `compose-project=`** (marque d'une app de
`up` : `down` laisse celles de Terraform, 10/12/2026). Provider épinglé :
**3.1.0** (`~> 3.1`). `export --branches` **prolonge** les
branches `clever-compose/<service>` du dépôt du projet (même règle que le
push : l'arbre décide, l'historique reste). Aucun secret en littéral : références d'addon
expansées par le shim, secrets en `file()` ou variables sensibles.

Manques du provider 3.1.0 (avertissements d'export, PR candidates) :
lifetime Task, redirections UDP, options d'addon (DocumentDB),
`elasticsearch_xxx` refusé par `dependencies` (corrigé sur `master`, non
publié : `terraform-dependency-es`).

---

## 8. Tests

```sh
cargo test                       # différentiel (expected.yaml figés), goldens du plan, exports, terraform validate
CLEVER_COMPOSE_REGEN_ORACLE=1 cargo test     # régénère les expected.yaml avec docker compose (oracle, jamais dépendance runtime)
CLEVER_COMPOSE_REGEN_GOLDEN=1 cargo test     # régénère plan.json, plan.diagnostics.txt, export/
cargo clippy --workspace --all-targets -- -D warnings   # doit passer sans rien (règle depuis le 16/09/2026)
```

Les `#[allow]` sont rares et justifiés en commentaire (`large_enum_variant`
sur `Resource`, `too_many_arguments` sur les fonctions de plan qui portent
tout le contexte, `result_large_err` sur le chargeur).

Corpus dans `crates/cc-compose/tests/corpus/<cas>/` : `compose.yaml`,
`expected.yaml` ou `expected.error`, `images.json` (fixture des configs
d'images), `plan-options.json` (`allow_ephemeral`, `private_registries`),
goldens. Cas réels (WordPress, Gitea, Nextcloud, Plausible, Immich, Mastodon,
Sentry) : ne pas modifier leur compose pour faire passer un plan ; un refus
est une sortie valide. Les cas synthétiques peuvent être annotés en
`x-clever`. Les répertoires vides du corpus portent un `.gitkeep`.

`terraform validate` tourne avec `TF_CLI_CONFIG_FILE` réduit à
`provider_installation { direct {} }` (le poste a un `~/.terraformrc` avec
`dev_overrides` et un build local du provider). Docker sur ce poste passe par
`newgrp docker <<'EOF' … EOF`. Tests réels dans l'organisation Test SBRUNAT
(`CLEVER_COMPOSE_ORG=orga_cd3ca43d-…`), avec des identifiants exportés dans un `env.sh`
du scratchpad, jamais lus par l'outil ; tout projet de test se détruit après
usage (`down --yes`, `terraform destroy`).

---

## 9. Commandes

```
clever-compose [-f FICHIER] [-p NOM] [--project-directory DIR] [--env-file F] [--profile P] <commande>
  plan [--json] | config | images | export [all|terraform|script] -o DIR [--branches]
  up [--dry-run] [--yes] [--no-wait] [--parallel N] [--allow-ephemeral]
  (plan, up, export, seed) [--build-flavor FLAVOR|disabled]
  seed --service SVC --dump FICHIER [--local]
  pull-config [--dry-run] [--service SVC...]
  down [--all] [--dry-run] [--yes] | stop | start | ps | logs [SERVICE...] [--since 1h] [-n N] [--follow]
  orgs | ui [--listen ADRESSE:PORT] [--no-open] [--public-url URL] [--api-key CLÉ] [--local-exec auto|on|off]
  api [--listen ADRESSE:PORT] [--cors ORIGINE...] [--public-url URL] [--api-key CLÉ] [--local-exec auto|on|off]
  login [--no-open] [--callback-port 8080] | logout
```
Features : `ui` (défaut, Node/npm requis au build) ⊃ `api` ⊃ rien (CLI seule).
Côté serveur, l'organisation passe en `X-CC-Org`, la clé en
`Authorization: Bearer` (middleware `require_key`, `/api/info` et le
callback OAuth exemptés).
`login` / `logout` gèrent les jetons du poste ; un échec d'identifiants
(`auth::looks_like_auth_failure`) propose `login`, interactivement dans un
terminal.
`api` sert l'API sans l'interface (front Vite bâti à part avec
`VITE_API_URL`, sinon même origine) ; CORS limité aux origines `--cors`,
qui sont aussi les seuls retours admis après la danse OAuth (`?return=`).
Scalabilité éditée depuis l'interface : `PUT /api/local/{id}/scaling`
écrit `x-clever` dans le compose par `compose::edit::set_xclever` (édition
textuelle, formatage conservé) ; `PUT /api/local/{id}/addon` de même pour
`plan`, `version`, `private` d'un addon, catalogue par `GET /api/addon-plans`
(18/09/2026 ; un addon existant n'est pas migré : `up` le signale, voir §10) ; `POST …/assets/sync` pousse les assets
sans `up`. L'éditeur de scaling porte aussi `build_flavor`, la barre
d'outils `--parallel`, la vue plateforme le build dédié servi, l'onglet
« Écarts » la reprise des réglages faits hors compose (30/09/2026).
`clap` (aide par commande, `--org` ou `CLEVER_COMPOSE_ORG`). `plan` affiche un résumé
lisible (ressources, coût, et sous chaque application les variables dont la
valeur est réécrite : FQDN de membre, identifiant d'addon, secret) puis les diagnostics ; `--json` pour le plan
brut. Sortie rendue par `ui.rs` (couleurs, progression, bilan ✔/✘).

---

## 10. Ouvert, reporté, décidé

- Reporté : **changement de plan d'un addon existant**. L'exécuteur ne
  fait que le signaler (`reconcile.rs`, « changement de plan manuel »).
  L'API de migration existe dans le client officiel
  (`POST /v2/organisations/{org}/addons/{id}/migrations`, corps
  `{planId, region, version}`, `@clevercloud/client` 12.5.0, console
  legacy `AddonMigrationSP`) ; sa disponibilité serveur n'est pas vérifiée
  (le propriétaire pense qu'elle ne l'est pas, 18/09/2026). Repli prévu :
  une Clever Task de migration (nouvel addon, dump, restore, rebascule
  des liaisons), sur le modèle de la tâche d'init.
- Reporté : DocumentDB dans l'export Terraform (pas d'attribut d'option
  dans le provider : ressource omise, id réel en variable
  `addon_<svc>_real_id`, `terraform-addon-options`) ; les autres points
  « choix vs défaut » proposés et non retenus (service à service par domaine
  public, protocole exigé, addon public ou groupe).
- SDK Rust : PR #81 (network groups) à rebaser, bug `v2::plan::list` sur
  `/v2/products/addonproviders`, routes applications à contribuer.
- Provider Terraform : PR candidates ci-dessus (§7). Pas de contribution
  externe pour le moment (décision du 16/09/2026).
- Le backlog vit dans les issues GitHub du dépôt (`gh issue list`), labels
  `reporté`, `plateforme`, `validation`, `produit` ; ce document et
  `summary.md` n'en gardent que la synthèse.
- Résolution du `domainName` par le DNS des network groups : commentaire
  posté sur axo#3168 ; si elle aboutit, le stub DNS devient inutile au profit
  d'un `search` dans `resolv.conf`.
