# Flashbake

Flashbake construit des images OCI à partir de Dockerfiles. Le moteur Rust fonctionne sans Docker, sans socket Docker et sans Docker-in-Docker. Sur Linux, il exécute les `RUN` dans des conteneurs OCI temporaires avec `crun`. La commande `docker build` peut être redirigée vers Flashbake en ajoutant un répertoire au `PATH`.

**État du projet** — Version 0.1.0 expérimentale, validée sur Linux x86-64. La compatibilité couvre les commandes et instructions décrites ci-dessous. La parité avec toutes les variantes de Docker et Buildx reste partielle.

## Construire sans Docker

Sous Linux, `flashbake build -t mon-app .` récupère les bases manquantes depuis le registre. Dès qu’un `RUN` nécessite leur système de fichiers, Flashbake extrait les couches sur disque et les [réutilise entre les builds](#mémoire-et-cache-de-la-base). Un `pull` préalable est facultatif.

Les [anciennes mesures](benchmarks/README.md) datent du cache de base compressé. Elles excluaient le téléchargement initial et certaines utilisaient le stockage Docker. Pour comparer les deux moteurs de bout en bout, chacun doit partir de son propre cache vide, récupérer les mêmes bases depuis le registre et produire la même sortie, par exemple une archive OCI. Le temps total inclut le téléchargement, l’extraction, le build et l’export.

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
sudo apt-get install -y crun util-linux uidmap ca-certificates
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

Avec un moteur Docker disponible, le raccourci résout les bases présentes dans ce moteur et charge le résultat si aucune autre sortie n’est demandée. Il contrôle l’ID des images avant de réutiliser un tag. `docker buildx build`, `docker image build` et `docker builder build` sont reconnus, ainsi que les préfixes courants `--context`, `--host` et `--config`. Les autres commandes sont transmises au vrai client Docker. Les contextes nommés ou distants passent par ce client. Un hôte Docker distant sert de stockage d’images, l’exécution native reste locale.

Avec un socket Unix récent, Flashbake transmet seulement les couches qui manquent si l’ID de la base dans Docker confirme ses descripteurs. Il vérifie l’image importée et réessaie l’import complet en cas de refus. `FLASHBAKE_FULL_LOAD=1` force le transfert complet. Les archives exportées explicitement restent autonomes. Lorsque la base est présente uniquement dans Docker, le transfert initial vers Flashbake est nécessaire. Sous Linux, la décompression des grandes couches gzip peut commencer pendant ce transfert pour une étape avec `RUN`.

Sans moteur Docker, `docker build -t nom .` produit une image dans le stockage Flashbake. Pour un pipeline autonome, utiliser `-o type=oci,dest=image.tar` ou `--push`. `docker run` et les autres commandes Docker requièrent un vrai moteur. La commande directe `flashbake build` utilise toujours son stockage par défaut, même si Docker est présent. Ajouter `--load` pour importer explicitement dans Docker.

Pour utiliser le raccourci depuis les sources après compilation, sans installer l’archive.

```sh
mkdir -p target/shim
ln -s ../release/flashbake target/shim/docker
export PATH="$PWD/target/shim:$PWD/target/release:$PATH"
```

## Image pour un job de CI

L’archive `flashbake-builder-linux-amd64.tar` contient le binaire glibc, le raccourci `docker`, `crun`, `unshare` et `uidmap` dans une image Debian 13 pour Linux amd64. L’utilisateur par défaut est `1000:1000`. Le [Dockerfile](ci/Dockerfile) laisse le point d’entrée libre pour le shell du runner. Les outils de compatibilité BuildKit sont optionnels et absents de cette image.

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

`flashbake push REGISTRE/PROJET:TAG` publie un tag déjà construit. `flashbake build --push -t REGISTRE/PROJET:TAG .` construit puis publie. Le client natif utilise les identifiants Docker disponibles pour le registre. Il utilise HTTPS, sauf pour `localhost` et `127.0.0.1` qui utilisent HTTP pour les registres de test. L’envoi a été vérifié avec un registre local anonyme.

## Couverture

| Domaine | Moteur natif |
| --- | --- |
| Contexte | Dossier local, `-f`, `-f -`, `.dockerignore`, exclusions propres au Dockerfile |
| Étapes | `FROM`, `scratch`, références de registre ou images locales, `AS`, `--target`, `COPY --from` par nom ou numéro, étapes inutilisées ignorées |
| Fichiers | `WORKDIR`, `COPY` simple et JSON, répertoires, jokers, `--link`, `--chown`, `--chmod` octal |
| Commandes | `RUN` shell et JSON, `SHELL`, `USER`, `--network=none`, montages `type=cache` partagés ou verrouillés |
| Configuration | `ARG`, `ENV`, `LABEL`, `ENTRYPOINT`, `CMD`, `VOLUME`, `EXPOSE`, `HEALTHCHECK`, `STOPSIGNAL`, `MAINTAINER` |
| Options courantes | `-t` répété, `--build-arg`, `--label`, `-q`, `--no-cache`, `--pull`, `--iidfile`, `--metadata-file`, `--platform`, `--progress=plain` |
| Sorties | Stockage OCI local, `type=oci`, `type=docker`, `type=tar`, `type=local`, `type=registry`, `type=cacheonly`, `--push` et `--load` |
| Plateformes | Images Linux amd64 et arm64. `RUN` natif sur l’architecture de la machine. `flashbake load --platform linux/amd64` sélectionne une image dans un index multiarchitecture. |

Avec `FLASHBAKE_ENGINE=auto`, le choix du moteur se fait avant tout `RUN`. Les options Buildx étendues, `ADD`, `ONBUILD` déclaré dans le Dockerfile, secrets, SSH, heredocs, contextes distants, certaines syntaxes de montage, attestations explicites et listes de plateformes utilisent le frontend Dockerfile de BuildKit. Le changement de moteur est annoncé sur stderr. Un échec pendant l’exécution ne relance jamais automatiquement les commandes dans un autre moteur.

`FLASHBAKE_ENGINE=native` impose le moteur Rust. `FLASHBAKE_ENGINE=buildkit` impose le moteur de compatibilité. Des instructions `ONBUILD` héritées sur une base `FROM` déclenchent également le mode de compatibilité automatique. Les options inconnues nécessitent un Buildx capable de les interpréter. Le stockage natif retient une image par tag. Pour plusieurs plateformes, spécifier une destination OCI ou `--push`. L’émulation pour exécuter des binaires étrangers reste à fournir.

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

Le moteur natif compresse en gzip au niveau 2 les nouvelles couches de l’image finale, y compris celles héritées d’une étape locale par `FROM`. Les couches des étapes qui servent uniquement de source à `COPY --from` restent au niveau 1. Les couches des images de base ne sont pas recompressées.

```sh
flashbake build -o type=oci,dest=image.tar,compression=gzip,compression-level=6 .
```

`compression-level` accepte les niveaux 0 à 9. Le niveau 0 conserve le format gzip. Pour produire des couches tar sans enveloppe gzip, utiliser `compression=uncompressed` sans préciser de niveau. Changer de niveau peut entraîner une nouvelle exécution des instructions qui produisent les couches concernées.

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

Le plafond du tmpfs concerne les couches en lecture. Les modifications d’un `RUN` utilisent un répertoire temporaire distinct sur le stockage du cache. Les étapes achevées sont enregistrées sous forme de couches OCI.

## Reproductibilité et limites

- Le stockage est dans `$FLASHBAKE_CACHE/v2` ou `~/.cache/flashbake/v2`. Le réserver à un seul utilisateur de confiance, hors du contexte. Les blobs sont adressés par SHA-256 et les tags sont publiés par remplacement atomique de l’index. Il n’y a pas encore de ramasse-miettes automatique.
- `COPY --link` construit une couche indépendante de la destination. Un `COPY` normal peut devoir lire l’index des chemins de la base pour suivre les liens et détecter les répertoires. Le cache des fichiers repose sur leur contenu, leurs droits et leur destination. Les dates des nouvelles entrées sont normalisées. Les attributs étendus et les fichiers spéciaux ne sont pas couverts de façon générale.
- À la première absence de cache `RUN`, un processus avec espace de montages privé prépare les couches et démarre un conteneur `crun` par instruction. Les écritures et suppressions sont converties en couches OCI, sans incorporer les montages de cache.
- `--no-cache` recalcule les étapes. Il conserve les bases, les index, les snapshots et les montages persistants. `--pull` force la consultation du registre. `FLASHBAKE_OFFLINE=1` bloque les opérations de registre et le moteur de compatibilité. Il laisse possible l’utilisation du stockage Docker par le raccourci.
- **Réseau et sécurité** — `--network=none` place les `RUN` natifs dans un espace réseau distinct. Par défaut et en mode `host`, ils partagent le réseau du builder. `FLASHBAKE_OFFLINE=1` seul n’isole pas les commandes. Exécuter uniquement des Dockerfiles, bases et contextes de confiance. Ce prototype ne fournit ni isolation multi-tenant, ni quotas CPU/mémoire des `RUN`, ni garantie de parité complète des politiques de sécurité Docker.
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
./scripts/test-examples.sh
```

Les tests natifs demandent `crun` et téléchargent les bases nécessaires. `test-compat.sh` vérifie le moteur de compatibilité, les secrets, un cache local externe et l’export multiarchitecture. `test-docker.sh` crée des tags temporaires sur un moteur Docker de test. `test-registry.sh` démarre un registre local avec `docker-registry`, `curl` et Python 3. `test-pipeline.py` simule un registre local qui bloque la première couche jusqu’à l’extraction de la cinquième et vérifie aussi le rejet des couches invalides. `test-examples.sh` vérifie les cinq exemples sans Docker. L’option `--docker` de `test-examples.sh` et de `test-compat.sh` contrôle aussi le résultat via `docker run`. Sur une machine de test systemd avec cgroup v2, `sudo ./scripts/test-memory.sh tester` compare les sorties à 192 Mio et 1 Gio pour le compte ordinaire `tester`. Depuis une archive binaire, définir `FLASHBAKE_BIN=bin/flashbake` pour lancer les scripts.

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
