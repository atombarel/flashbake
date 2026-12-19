# Flashbake

Flashbake construit des images OCI à partir de Dockerfiles. Le moteur Rust fonctionne sans Docker, sans socket Docker et sans Docker-in-Docker. Sur Linux, il exécute les `RUN` dans des conteneurs OCI temporaires avec `crun`. La commande `docker build` peut être redirigée vers Flashbake en ajoutant un répertoire au `PATH`.

**État du projet** — Version 0.1.0 expérimentale, validée sur Linux x86-64. La compatibilité couvre les commandes et instructions décrites ci-dessous. Le contrôleur macOS peut déléguer les commandes à un worker Linux. La [référence native](docs/native.md) précise les formats pris en charge et les différences avec Buildx.

## Construire sans Docker

Sous Linux, `flashbake build -t mon-app .` récupère les bases manquantes depuis le registre. Dès qu’un `RUN` nécessite leur système de fichiers, Flashbake extrait les couches sur disque et les [réutilise entre les builds](#mémoire-et-cache-de-la-base). Un `pull` préalable est facultatif.

Les [mesures à froid et après modification du code](benchmarks/cold-warm/README.md) comparent Flashbake et Docker sur Go, Node et Python jusqu’à l’export OCI. Le premier build inclut le téléchargement et l’extraction de la base. Les [anciennes mesures](benchmarks/README.md) excluaient le téléchargement initial et certaines utilisaient le stockage Docker.

## Essayer sur Linux x86-64

Depuis le répertoire où se trouve l’archive. Le paquet standard contient le binaire glibc. Le paquet `flashbake-linux-amd64-musl.tar.gz` contient un binaire statique et les mêmes exemples.

```sh
tar -xzf flashbake-linux-amd64.tar.gz
cd flashbake-linux-amd64
export PATH="$PWD/bin:$PATH"
flashbake --version
flashbake pull alpine:3.22
FLASHBAKE_OFFLINE=1 flashbake build -t demo:hello -o type=oci,dest=hello.tar examples/hello
flashbake inspect demo:hello
```

Le premier `pull` prépare la base hors contexte de build. L’extraction sous Linux utilise `unshare` et les mappages d’identifiants décrits ci-dessous. Si les espaces de noms sont indisponibles, `flashbake pull --no-unpack alpine:3.22` suffit pour cet exemple. Un build composé de métadonnées et de `COPY` peut produire l’archive sans runtime ni privilèges particuliers.

Pour `RUN`, installer les dépendances Linux. Exemple Debian 13 dans une machine de développement ou un runner de confiance.

```sh
sudo apt-get install -y crun util-linux uidmap ca-certificates git openssh-client
grep "^$(id -un):" /etc/subuid /etc/subgid
unshare --map-root-user --map-auto --mount -- true
flashbake build --network=none --build-arg GREETING=salut -t demo:multi examples/multistage
flashbake save -o multi.tar demo:multi
```

Il faut un noyau autorisant les espaces de noms utilisateur, les montages privés et OverlayFS, ainsi qu’un système de fichiers compatible. Prévoir des plages d’UID et GID subordonnés couvrant les propriétaires présents dans les images. Sans plages, seul le mappage de l’utilisateur courant vers root est disponible. Un conteneur CI qui interdit `unshare` ou les montages bloquera les `RUN` natifs. Lancer Flashbake comme utilisateur ordinaire dès que possible.

## Reprendre les commandes Docker existantes

Depuis le dossier extrait, ajouter le répertoire `shim` pour la session courante. Il contient un lien relatif vers le même binaire. Aucune commande système n’est remplacée sur disque.

```sh
export PATH="$PWD/shim:$PATH"
docker build --network=none -t demo:multi examples/multistage
docker run --rm --network none --pull=never demo:multi
# bonjour monde
```

Avec un moteur Docker disponible, le raccourci résout les bases présentes dans ce moteur et charge le résultat si aucune autre sortie n’est demandée. Il contrôle l’ID des images avant de réutiliser un tag. `docker buildx build`, `docker image build` et `docker builder build` sont reconnus, ainsi que les préfixes courants `--context`, `--host` et `--config`. Les autres commandes sont transmises au vrai client Docker. Les contextes du moteur Docker nommés ou distants passent par ce client. Le choix du moteur de stockage Docker est indépendant du worker qui exécute les commandes.

Avec un socket Unix récent, Flashbake transmet seulement les couches qui manquent si l’ID de la base dans Docker confirme ses descripteurs. Il vérifie l’image importée et réessaie l’import complet en cas de refus. `FLASHBAKE_FULL_LOAD=1` force le transfert complet. Les archives exportées explicitement restent autonomes. Lorsque la base est présente uniquement dans Docker, le transfert initial vers Flashbake est nécessaire. Sous Linux, la décompression des grandes couches gzip peut commencer pendant ce transfert pour une étape avec `RUN`.

Sans moteur Docker, `docker build -t nom .` produit une image dans le stockage Flashbake. Pour un pipeline autonome, utiliser `-o type=oci,dest=image.tar` ou `--push`. `docker run` et les autres commandes Docker requièrent un vrai moteur. La commande directe `flashbake build` utilise toujours son stockage par défaut, même si Docker est présent. Ajouter `--load` pour importer explicitement dans Docker.

Pour utiliser le raccourci depuis les sources après compilation, sans installer l’archive.

```sh
mkdir -p target/shim
ln -s ../release/flashbake target/shim/docker
export PATH="$PWD/target/shim:$PWD/target/release:$PATH"
```

## Image pour un job de CI

L’archive `flashbake-builder-linux-amd64.tar` contient le binaire glibc, le raccourci `docker`, `crun`, `unshare`, `uidmap`, Git et OpenSSH dans une image Debian 13 pour Linux amd64. L’utilisateur par défaut est `1000:1000`. Le [Dockerfile](ci/Dockerfile) laisse le point d’entrée libre pour le shell du runner. Les outils de compatibilité BuildKit sont optionnels et absents de cette image.

Une fois l’image disponible dans le runner, le script du job peut conserver la commande suivante. Monter un cache inscriptible hors du contexte si le runner n’a pas de répertoire personnel persistant. Le contexte et le dossier de sortie doivent être accessibles à l’utilisateur du job.

```sh
docker build --network=none -t mon-app:ci -o type=oci,dest=image.tar .
```

Pour tester le job localement, exécuter les commandes suivantes depuis le dossier contenant les exemples et adapter le chemin de l’archive. Le moteur Docker extérieur lance seulement le job. Le build intérieur dispose d’un répertoire temporaire, sans socket, sans réseau ni capacités Linux. L’archive `payload.tar` contient le fichier `/message`.

```sh
docker image load -i dist/flashbake-builder-linux-amd64.tar
docker run --rm -i --pull=never --read-only --network none --cap-drop=ALL \
  --security-opt=no-new-privileges --tmpfs /tmp:rw,noexec,nosuid,nodev,mode=1777 \
  -e FLASHBAKE_CACHE=/tmp/cache -e FLASHBAKE_OFFLINE=1 \
  -v "$PWD/examples/hello:/src:ro" flashbake-builder:0.1.0 \
  docker build -f - -o type=oci,dest=- /src >payload.tar <<'EOF'
FROM scratch
COPY message /message
EOF
```

Ce profil convient à `COPY` et aux métadonnées. Pour les `RUN`, utiliser un runner qui autorise les espaces de noms utilisateur, les mappages d’identifiants et les montages décrits plus haut. Une machine Linux ou un LXC configuré pour cet usage peut exécuter directement le binaire. La présence de `crun` dans l’image ne lève aucune restriction du moteur hôte.

## Utilisation sans Docker

```sh
# Un tag local et un identifiant réutilisable
flashbake build --network=none -t demo:local --iidfile image.id examples/multistage
flashbake inspect "$(cat image.id)"

# Export OCI, puis import dans un autre cache
flashbake build -o type=oci,dest=app.tar -t demo:export examples/hello
FLASHBAKE_CACHE="$PWD/second-store" flashbake load -i app.tar -t demo:import

# Dossier de fichiers et étape intermédiaire
flashbake build --network=none --target build -o type=local,dest=output examples/multistage

# Image Node avec deux RUN et un utilisateur non privilégié
flashbake build --network=none -t demo:node examples/node

# Dépendance npm locale, cache, compilation et copie du répertoire dist
flashbake build --network=none -t demo:npm examples/npm

# Examiner les phases sur stderr
FLASHBAKE_TIMINGS=1 flashbake build --network=none --no-cache -t demo:multi examples/multistage
```

## Construire pour plusieurs plateformes

Une seule commande peut écrire plusieurs sorties. Cet exemple crée un tag local qui désigne un index OCI, archive les deux images et extrait les fichiers de chaque plateforme dans un sous-répertoire distinct.

```sh
flashbake build --platform linux/amd64,linux/arm64 -t demo:multiarch \
  --annotation index:org.opencontainers.image.title=demo \
  -o type=oci,dest=multiarch.tar -o type=local,dest=files examples/hello
flashbake inspect demo:multiarch
flashbake inspect --platform linux/arm64 demo:multiarch
flashbake save -o release.tar demo:multiarch demo:hello
FLASHBAKE_CACHE="$PWD/second-store" flashbake load -i release.tar
```

`load` reprend les noms présents dans l’archive. `-t` permet de renommer une image ou un index et `--platform` de sélectionner une architecture. Les archives OCI et les archives Docker contenant `manifest.json` sont acceptées. `pull` prépare une base dans le cache. Les commandes `inspect`, `save` et `push` portent sur les résultats de `build` ou `load`.

Pour publier, utiliser `flashbake build --push -t REGISTRE/PROJET:TAG .` ou `flashbake push REGISTRE/PROJET:TAG`. `--push --load` publie le même résultat dans le registre et dans Docker. Un chargement multiarchitecture nécessite un moteur capable de stocker un index. Le [guide du moteur natif](docs/native.md) détaille les certificats, les miroirs, le cache distant, les limites d’exécution et les attestations.

## Couverture

| Domaine | Moteur natif |
| --- | --- |
| Contextes | Dossier, entrée standard, tar compressé, Git, HTTP(S), `--build-context`, `.dockerignore` et exclusions propres au Dockerfile |
| Étapes | `FROM`, `scratch`, `AS`, `--target`, `COPY --from`, `ONBUILD`, dépendances de montage, branches indépendantes en parallèle |
| Fichiers | `WORKDIR`, `COPY` et `ADD`, heredocs, archives, URL, Git, `--checksum`, `--link`, `--exclude`, `COPY --parents`, `--chown`, `--chmod` octal ou symbolique |
| Commandes | `RUN` shell, JSON ou heredoc, `SHELL`, `USER`, `--network`, `--security`, `--device`, montages `bind`, `cache`, `tmpfs`, `secret` et `ssh` |
| Configuration | `ARG`, arguments de plateforme et de proxy, `ENV`, `LABEL`, `ENTRYPOINT`, `CMD`, `VOLUME`, `EXPOSE`, `HEALTHCHECK`, `STOPSIGNAL`, `MAINTAINER` |
| Contrôle | `--check`, `--call`, `--no-cache-filter`, `--no-cache`, `--pull`, `--iidfile`, `--metadata-file`, progression texte, TTY et JSON |
| Sorties | Stockage OCI, `image`, `oci`, `docker`, `tar`, `local`, `registry`, `cacheonly`, `-o` répété, annotations, provenance et SBOM |
| Plateformes | Linux amd64, arm64, arm/v7, 386, ppc64le, s390x, riscv64 et autres variantes. Sélection par version de Windows et construction des couches de fichiers Windows. |
| Cache | `--cache-from` et `--cache-to` vers un dossier, un registre, une image, S3 ou GitHub Actions v2. Clés de cache propres à Flashbake. |

Le moteur natif exécute les commandes des images Linux sur un worker Linux. Depuis macOS, `FLASHBAKE_WORKER` permet d’utiliser un [worker Flashbake distant](docs/native.md#worker-linux). Sur le worker, les exécutables étrangers peuvent utiliser `binfmt_misc` ou QEMU. Les images Windows acceptent les opérations de fichiers et de configuration. Leurs `RUN` nécessitent un worker Windows compatible avec BuildKit.

`FLASHBAKE_ENGINE=auto` sélectionne le moteur avant le premier `RUN`. Un frontend inconnu, une option non prise en charge par le sélecteur natif ou l’absence de worker Linux pour un `RUN` peuvent déclencher le mode BuildKit. Le changement est annoncé sur stderr. Une commande qui a échoué ne sera jamais relancée automatiquement par un autre moteur. `FLASHBAKE_ENGINE=native` impose le moteur Rust et `FLASHBAKE_ENGINE=buildkit` impose le moteur de compatibilité.

### Moteur de compatibilité optionnel

Un client `docker-buildx` autonome et un worker BuildKit suffisent. Le script Linux amd64 installe, dans un répertoire neuf et sans modifier le système, [BuildKit 0.35.2](https://github.com/moby/buildkit/releases/tag/v0.35.2) et [Buildx 0.39.1](https://github.com/docker/buildx/releases/tag/v0.39.1), avec vérification SHA-256. Le téléchargement est facultatif si ces outils sont déjà installés.

```sh
sudo apt-get install -y rootlesskit uidmap curl
tools="$HOME/.local/lib/flashbake/buildkit-0.35.2-buildx-0.39.1"
./scripts/install-compat.sh "$tools"
export PATH="$tools:$PATH"
export FLASHBAKE_BUILDX="$tools/docker-buildx"
```

Flashbake démarre `buildkitd` avec `rootlesskit` sous un utilisateur ordinaire, puis l’arrête en fin d’invocation. Sous root, `buildkitd` est lancé directement. `BUILDKIT_HOST` permet de choisir un worker existant. Ce chemin possède son propre cache et ne bénéficie pas des temps du moteur Rust. Les bases présentes uniquement dans le stockage natif ou dans Docker ne sont pas publiées automatiquement au worker.

## Compression des couches

Le moteur natif compresse en gzip au niveau 2 les nouvelles couches de l’image finale, y compris celles héritées d’une étape locale par `FROM`. Les couches des étapes qui servent uniquement de source à `COPY --from` restent au niveau 1. Les couches des images de base conservent leur encodage par défaut. `force-compression=true` les convertit également.

```sh
flashbake build -o type=oci,dest=image.tar,compression=gzip,compression-level=6 .
```

Les formats `gzip` et `estargz` acceptent les niveaux 0 à 9. `compression=zstd` utilise les types de média OCI et accepte les niveaux 0 à 22. Le niveau 0 conserve le format gzip. Pour produire des couches tar sans enveloppe gzip, utiliser `compression=uncompressed` sans préciser de niveau. Changer de niveau peut entraîner une nouvelle exécution des instructions qui produisent les couches concernées.

## Mémoire et cache de la base

Sous Linux, `flashbake pull` conserve les blobs compressés pour l’export et prépare par défaut un répertoire extrait et un index par couche. Les couches sont identifiées par leur digest et partagées entre images. Une mise à jour de la base ne demande d’extraire que les couches manquantes. Les deux représentations occupent de la place sur disque et le cache ne se purge pas automatiquement.

Depuis un registre, Flashbake télécharge jusqu’à quatre couches simultanément. Sous Linux, `pull` et les builds natifs qui ont besoin d’un système de fichiers pour `RUN` peuvent extraire deux couches en parallèle pendant les téléchargements suivants. Chaque nouvelle couche doit passer la vérification de taille et de SHA-256 avant son extraction. L’ordre d’application reste celui du manifeste, même quand les téléchargements se terminent dans un autre ordre. Si une couche échoue, Flashbake conserve les couches valides et laisse la référence précédente intacte.

```sh
flashbake pull node:24-alpine
FLASHBAKE_OFFLINE=1 flashbake build --network=none -t demo:node examples/node
```

`pull --unpack` reste accepté sous Linux. Pour télécharger uniquement les blobs et la configuration, utiliser `pull --no-unpack` (comportement par défaut hors Linux). Cette option laisse les répertoires déjà extraits en place. Un build natif ultérieur qui exécute un `RUN` prépare la base manquante sur disque, même avec `--no-cache`. Le raccourci `docker build` connecté au moteur Docker conserve sa stratégie d’import temporaire.

Les couches intermédiaires produites par le build peuvent être extraites dans un tmpfs privé. Sa taille maximale par build est la moitié de la mémoire disponible estimée au lancement du worker. Sur Linux, Flashbake lit `MemAvailable` et tient compte des limites `memory.high` et `memory.max` visibles dans la hiérarchie cgroup v2. Le tmpfs ne réserve pas cette mémoire à l’avance. Les couches trop grandes passent sur disque. Un manque de place pendant l’extraction déclenche une nouvelle extraction sur disque, avant de lancer la commande.

| Réglage | Effet |
| --- | --- |
| `FLASHBAKE_TIMINGS=1` | Affiche les phases, la limite du tmpfs et les octets qu’il contient en fin de build. Cette dernière mesure exclut les processus, les tampons et le cache du noyau. |
| `FLASHBAKE_TMPFS_MIB=4096` | Remplace le calcul automatique par un plafond explicite de 4 Gio. Le noyau continue à appliquer ses limites. Ajuster en fonction du nombre de builds concurrents et des besoins des commandes. |
| `FLASHBAKE_SNAPSHOTTER=tmpfs` | Lors du build, préfère le tmpfs aussi pour les bases sans répertoire extrait. Pour un cache temporaire, associer ce réglage à `pull --no-unpack` ou lancer directement le build. |
| `FLASHBAKE_SNAPSHOTTER=disk` | Désactive le tmpfs des couches. Les répertoires extraits restent dans le cache. |
| `FLASHBAKE_SYNC_OVERLAY=1` | Force un OverlayFS classique. Par défaut, le répertoire temporaire d’écriture de chaque `RUN` utilise [le mode volatile du noyau](https://docs.kernel.org/filesystems/overlayfs.html#volatile-mount) quand il est disponible. Il n’est jamais réutilisé après un arrêt brutal. |

Le plafond du tmpfs concerne les couches en lecture. Les modifications d’un `RUN` utilisent un répertoire temporaire distinct sur le stockage du cache. Si le noyau refuse ce système de fichiers comme couche inscriptible, le worker peut utiliser le même tmpfs plafonné avant d’exécuter la commande. Les étapes achevées sont enregistrées sous forme de couches OCI.

## Reproductibilité et limites

- Le stockage est dans `$FLASHBAKE_CACHE/v2` ou `~/.cache/flashbake/v2`. Le réserver à un seul utilisateur de confiance, hors du contexte. Les blobs sont adressés par SHA-256 et les tags sont publiés par remplacement atomique de l’index. `flashbake prune --dry-run` affiche les entrées supprimables. `flashbake prune` nettoie les caches de travail et les blobs inutilisés. `--all` inclut les bases et les images sans tag. Les images nommées sont conservées.
- `COPY --link` construit une couche indépendante de la destination. Un `COPY` normal peut devoir lire l’index des chemins de la base pour suivre les liens et détecter les répertoires. Le cache des fichiers repose sur leur contenu, leurs droits et leur destination. Les dates des nouvelles entrées sont normalisées. Les couches conservent les liens physiques, les FIFO, les périphériques et les attributs étendus pris en charge. La création de périphériques exige les permissions du noyau. Les sorties locales ne rétablissent ni les bits setuid/setgid ni les capacités de fichier sur l’hôte.
- À la première absence de cache `RUN`, un processus avec espace de montages privé prépare les couches et démarre un conteneur `crun` par instruction. Les écritures et suppressions sont converties en couches OCI, sans incorporer les montages de cache.
- `--no-cache` recalcule les étapes. Il conserve les bases, les index, les snapshots et les montages persistants. `--pull` force la consultation du registre. `FLASHBAKE_OFFLINE=1` bloque les opérations de registre et le moteur de compatibilité. Il laisse possible l’utilisation du stockage Docker par le raccourci.
- **Réseau et sécurité** — `--network=none` place les `RUN` natifs dans un espace réseau distinct. Par défaut et en mode `host`, ils partagent le réseau du builder. `FLASHBAKE_OFFLINE=1` seul n’isole pas les commandes. Exécuter uniquement des Dockerfiles, bases et contextes de confiance. Les limites CPU, mémoire et PID requièrent une hiérarchie cgroup accessible au worker. Le profil seccomp natif diffère du profil Docker. Cette version vise les environnements de confiance mono-utilisateur.
- L’historique, les horodatages, les digests, la compression, les messages de progression, les métadonnées de build et les attestations peuvent différer de BuildKit. Les tests comparent les résultats observables des cas documentés.

## Compiler et vérifier

Dans les sources, utiliser Rust stable récent, CMake, un compilateur C et les outils de compilation usuels. Les builds vérifiés utilisent Rust 1.100.1 sur Linux x86-64 et 1.98.1 sur macOS ARM64.

```sh
cargo build --release --locked
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --release --locked

# Tests d’intégration sur Linux
./scripts/test-linux.sh
./scripts/test-compat.sh
./scripts/test-docker.sh
./scripts/test-registry.sh
./scripts/test-pipeline.py
./scripts/test-contexts.py
./scripts/test-cache.py
./scripts/test-registry-tls.py
./scripts/test-ssh.sh
./scripts/test-attributes.sh
./scripts/test-examples.sh

# Tests facultatifs
./scripts/test-buildkit.sh
./scripts/test-platforms.py --windows
```

Depuis une archive binaire, définir `FLASHBAKE_BIN=bin/flashbake`. Les tests qui exécutent des instructions `RUN` utilisent `crun` et téléchargent les bases nécessaires.

| Scripts dans `scripts/` | Vérifications et prérequis |
| --- | --- |
| `test-linux.sh`, `test-compat.sh` | Exécution native, montages, limites, secrets, cache partagé et export multiarchitecture. Le premier lance également `test-run-features.sh`. |
| `test-platforms.py` | Télécharge Alpine pour sept plateformes, puis compare les en-têtes ELF de BusyBox avec chaque entrée de l’index après un cycle d’export et d’import hors ligne. L’option `--windows` ajoute Nano Server, vérifie `os.version` et copie `cmd.exe` sans l’exécuter. Fonctionne aussi sous macOS. |
| `test-buildkit.sh` | Avec Buildx et BuildKit installés, teste `--call`, `--check`, l’import d’un index attesté sous deux tags et la réutilisation hors ligne d’un contexte OCI. |
| `test-contexts.py`, `test-cache.py`, `test-registry-tls.py` | Services locaux pour Git, HTTP, les caches S3 et GitHub Actions, les certificats et les nouvelles tentatives. Prévoir Python 3, Git et OpenSSL. |
| `test-registry.sh`, `test-pipeline.py` | Envoi, montage inter-dépôts et miroirs avec `docker-registry`, `curl` et Python 3. Le registre simulé vérifie aussi le chevauchement de l’extraction avec les téléchargements et le rejet des couches invalides. |
| `test-ssh.sh`, `test-attributes.sh` | Transfert d’agent avec OpenSSH et capacités de fichiers avec `libcap2-bin` sur un worker autorisé à les définir. |
| `test-docker.sh`, `test-examples.sh` | Le premier crée des tags temporaires dans Docker. Le second vérifie les cinq exemples sans Docker. Avec `--docker`, `test-examples.sh` et `test-compat.sh` vérifient aussi le résultat via `docker run`. |
| `test-memory.sh` | Sur une machine de test systemd avec cgroup v2, `sudo ./scripts/test-memory.sh tester` compare les sorties à 192 Mio et 1 Gio pour le compte ordinaire `tester`. |

Le script `scripts/package.py` assemble les deux binaires amd64 déjà compilés, les exemples et les sources. Il compare le binaire glibc aux empreintes des mesures présentes. Pour refaire un paquet avec un autre binaire, fournir un nouveau jeu de mesures ou archiver les anciens JSON hors de `benchmarks/`.

```sh
# Sur Linux x86-64 avec musl-tools et rustup
rustup target add x86_64-unknown-linux-musl
cargo build --release --locked --target x86_64-unknown-linux-musl
python3 scripts/package.py
(cd dist && sha256sum -c SHA256SUMS)
```

Le paquet de CI se construit depuis le binaire Linux avec Flashbake lui-même. Le build télécharge les paquets Debian sur le réseau. Le digest de la base amd64 est fixé dans le Dockerfile, les versions de paquets dépendent de la date de construction. Le script de distribution contrôle les empreintes des blobs et vérifie que l’exécutable embarqué correspond au binaire glibc mesuré.

```sh
./scripts/package-builder.sh
./scripts/test-builder.sh dist/flashbake-builder-linux-amd64.tar
# Sur un moteur Docker de test, ajouter un essai du job en lecture seule
./scripts/test-builder.sh dist/flashbake-builder-linux-amd64.tar --docker
python3 scripts/package.py --builder dist/flashbake-builder-linux-amd64.tar
```
