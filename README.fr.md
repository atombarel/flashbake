# Flashbake

[English](README.md) · [Mesures](benchmarks/README.fr.md) · [Documentation](#documentation)

**Construisez vos images de conteneur à partir de vos Dockerfiles existants, rapidement, sans démon Docker et sans runner CI privilégié.**

Flashbake est un seul binaire. Il lit un Dockerfile, l’exécute et publie une image OCI standard dans n’importe quel registre. Il fonctionne dans un pod Kubernetes ordinaire, là où Docker-in-Docker exige `privileged: true` et où BuildKit rootless ne démarre pas.

- **Il fonctionne là où Docker ne peut pas.** Les instructions `RUN` s’exécutent dans un conteneur CI par défaut, non privilégié : sans démon, sans socket Docker, sans espaces de noms utilisateur.
- **Il est rapide.** Dans les mesures ci-dessous, un premier build ou une reconstruction après une modification, dans un job CI neuf, est 4 à 6 fois plus rapide qu’avec Kaniko ou Docker-in-Docker.
- **Votre Dockerfile ne change pas.** Les builds multi-étapes, `RUN --mount`, `COPY --link`, les heredocs et les arguments de build sont pris en charge, avec les options de `docker build`.
- **Le résultat est standard.** Images OCI, publication dans un registre, archives OCI et Docker, index multi-plateformes, attestations SBOM et de provenance.

> **État du projet.** Version 0.1.0, expérimentale. Testée sur Linux amd64 et arm64. Sous macOS, Flashbake construit les images dont le Dockerfile ne contient pas de `RUN`.

## Quelle vitesse ?

### Des Dockerfiles avec `RUN`, dans un conteneur CI jetable

Huit projets d’exemple de ce dépôt : Node.js, npm, Go, Python, Redis, nginx, PostgreSQL et un build multi-étapes. Chaque build démarre dans un conteneur neuf. Seul un registre transmet le cache d’un build au suivant, comme sur un runner CI éphémère.

| Outil | Premier build | Rien n’a changé | Fichier source modifié |
|---|---:|---:|---:|
| **Flashbake**, conteneur non privilégié | **1,2 s** | **0,4 s** | **1,1 s** |
| Kaniko, conteneur non privilégié | 5,4 s | 0,4 s | 4,5 s |
| Docker-in-Docker, conteneur privilégié | 7,1 s | 2,1 s | 6,8 s |

Moyenne géométrique des huit projets, build et export. Linux amd64, 4 vCPU, 8 Go, images de base servies par un registre local.

### Empaqueter une application déjà construite

Un Dockerfile avec `COPY`, `ENV`, `LABEL` et `USER`, mais sans `RUN` : une image de base Ubuntu et Node.js de 690 Mo, plus 425 Mo de dépendances réparties en 32 000 fichiers. Chaque build s’exécute dans un pod neuf et publie l’image.

| Outil | Premier build | Code modifié | Rien n’a changé | Dépendances modifiées |
|---|---:|---:|---:|---:|
| **Flashbake** | **9,8 s** | 9,4 s | 7,5 s | 9,8 s |
| **Flashbake**, cache dans le registre | 10,0 s | **7,0 s** | **3,9 s** | **8,3 s** |
| BuildKit, cache dans le registre, `COPY --link` | 28,6 s | 25,0 s | 7,3 s | 29,0 s |
| BuildKit, cache dans le registre | 49,9 s | 53,7 s | 7,2 s | 52,8 s |
| Docker-in-Docker | 62,3 s | 60,8 s | 61,2 s | 60,7 s |

Médiane de trois exécutions, build et publication. Kubernetes (RKE2, containerd), 12 cœurs, volume réseau sur SSD, sans limite CPU. Flashbake s’exécutait dans un pod non privilégié par défaut. BuildKit et Docker-in-Docker ont nécessité un pod privilégié sur ce cluster. Flashbake a aussi écrit 75 Mo sur le disque là où Docker-in-Docker en a écrit 2,5 Go, et a utilisé 1,2 Go de mémoire au maximum au lieu de 4,0 Go.

### Là où Flashbake ne gagne pas

- **Un démon Docker chaud et durable.** Sur un poste qui conserve son démon et son cache local, Docker reconstruit certains projets plus vite. Après la modification d’un fichier source, l’exemple Go prend 0,9 s avec Docker et 1,6 s avec Flashbake.
- **Les builds où il n’y a rien à faire.** Quand rien n’a changé et que BuildKit importe un cache de registre, les deux terminent en 7 s environ sur l’exemple d’empaquetage. Flashbake ne passe devant qu’avec son propre cache de registre.

Le premier tableau repose sur une seule exécution par projet et par phase, sur une machine de test partagée. Les petits écarts y relèvent du bruit. [Méthodes, données brutes et autres cas](benchmarks/README.fr.md).

## Premier essai

Compilez Flashbake avec une chaîne Rust récente, un compilateur C et CMake, puis construisez le plus petit [exemple](examples/hello/Dockerfile).

```sh
cargo build --release --locked
export PATH="$PWD/target/release:$PATH"

flashbake build -t demo:hello -o type=oci,dest=hello.tar examples/hello
flashbake inspect demo:hello
```

Cet exemple ne contient pas de `RUN` : il fonctionne sous Linux et macOS sans autre outil. Pour publier une image, lancez `flashbake build --push -t registry.example.com/equipe/app:1.0 .` Flashbake lit les identifiants du registre dans la configuration du client Docker (`~/.docker/config.json` ou `$DOCKER_CONFIG`).

## Cas d’usage courants

### Construire des images dans une CI Kubernetes sans pod privilégié

Ce cas remplace un service Docker-in-Docker ou un job Kaniko. Construisez une fois l’image CI à partir de [ci/Dockerfile.pod](ci/Dockerfile.pod) (voir [Compiler depuis les sources](#compiler-depuis-les-sources)) et publiez-la dans votre registre. Le job GitLab n’a alors besoin d’aucun service, d’aucun socket et d’aucun réglage particulier du runner.

```yaml
build-image:
  image:
    name: "$FLASHBAKE_CI_IMAGE"   # l'image construite à partir de ci/Dockerfile.pod
    entrypoint: [""]
  variables:
    IMAGE: "$CI_REGISTRY_IMAGE:$CI_COMMIT_SHA"
  script:
    - flashbake build -t "$IMAGE" .
    - export DOCKER_CONFIG="$(mktemp -d)"
    - auth="$(printf '%s:%s' "$CI_REGISTRY_USER" "$CI_REGISTRY_PASSWORD" | base64 -w0)"
    - printf '{"auths":{"%s":{"auth":"%s"}}}' "$CI_REGISTRY" "$auth" > "$DOCKER_CONFIG/config.json"
    - flashbake push "$IMAGE"
```

Le conteneur du job doit s’exécuter en root avec les capacités par défaut, ce qui est le réglage par défaut d’un pod Kubernetes. Le job écrit les identifiants du registre après le build : ils ne sont donc pas sur le disque pendant l’exécution des commandes du Dockerfile. Si votre image de base est privée, écrivez-les avant le build. Un [job complet](ci/gitlab-ci.yml) est fourni. Lisez [Est-ce sûr ?](#est-ce-sûr-) avant d’activer ce mode pour un projet.

### Réutiliser le travail entre des jobs CI jetables

Un runner neuf démarre avec un disque vide. Stockez le cache de build dans votre registre, à côté de l’image.

```sh
flashbake build --push -t "$IMAGE" \
  --cache-from type=registry,ref="$CI_REGISTRY_IMAGE/cache" \
  --cache-to type=registry,ref="$CI_REGISTRY_IMAGE/cache",mode=max .
```

Les étapes inchangées sont sautées et les couches inchangées ne sont pas renvoyées. Les dossiers locaux, S3 et le cache de GitHub Actions sont aussi acceptés. Dans un conteneur CI non privilégié, définissez `FLASHBAKE_POD_CACHE_WRITE=1` pour autoriser l’export du cache, et seulement sur les branches protégées : un job qui peut écrire le cache peut modifier ce que construisent les jobs suivants.

### Garder vos commandes `docker build`

Flashbake répond au nom `docker`. Placez un lien vers lui en tête de votre `PATH`, et les scripts existants continuent de fonctionner.

```sh
mkdir -p ~/.local/lib/flashbake
ln -s "$(command -v flashbake)" ~/.local/lib/flashbake/docker
export PATH="$HOME/.local/lib/flashbake:$PATH"

docker build -t app:dev .
```

`docker build`, `docker buildx build` et `docker image build` sont traités par Flashbake. Toutes les autres commandes sont transmises au vrai client Docker. Si un moteur Docker est présent, l’image y est chargée : `docker run app:dev` fonctionne ensuite.

### Construire sur une machine Linux sans root

Sur un poste de travail, une machine virtuelle ou un runner qui autorise les espaces de noms utilisateur, chaque `RUN` s’exécute dans son propre conteneur isolé, sous votre compte ordinaire.

```sh
sudo apt-get install -y crun uidmap util-linux
flashbake build -t app:dev .
```

### Construire pour plusieurs plateformes, ou exporter des fichiers

```sh
# Un index d'images pour deux architectures
flashbake build --platform linux/amd64,linux/arm64 --push -t registry.example.com/equipe/app:1.0 .

# Une archive OCI, une archive pour `docker load`, ou les fichiers de la dernière étape
flashbake build -o type=oci,dest=image.tar .
flashbake build -o type=docker,dest=image.tar -t app:dev .
flashbake build -o type=local,dest=out .
```

Un `RUN` pour une autre architecture nécessite QEMU (`binfmt_misc`) sur la machine et l’exécution isolée. Dans un conteneur CI non privilégié, construisez une plateforme par job.

## Comment `RUN` fonctionne sans privilèges

Flashbake choisit un mode d’exécution au premier `RUN` absent du cache.

| Mode d’exécution | Choisi quand | Où s’exécute un `RUN` |
|---|---|---|
| Isolé | Le noyau autorise les espaces de noms utilisateur et de montage : postes de travail, machines virtuelles, pods avec `hostUsers: false` | Dans un conteneur OCI distinct lancé avec `crun`, un par instruction |
| En place | Les espaces de noms sont interdits, et Flashbake s’exécute en root dans un conteneur jetable issu de l’image CI | Dans le système de fichiers du conteneur du job lui-même |

L’exécution en place reprend le modèle de Kaniko. Flashbake remplace le système de fichiers racine du conteneur du job par celui de l’étape de build, lance la commande comme un processus ordinaire, puis enregistre les fichiers modifiés dans une couche OCI. Ses propres fichiers se trouvent sous `/flashbake` et ne sont jamais touchés. Hors de son image CI, Flashbake refuse ce mode, sauf si vous définissez `FLASHBAKE_RUNTIME=pod` et `FLASHBAKE_POD_EPHEMERAL=1`. Il refuse toujours de s’exécuter sur une machine dont le premier processus est `systemd` ou `init`.

Si aucun mode n’est disponible, le build s’arrête avec une explication. Les Dockerfiles sans `RUN` n’ont besoin d’aucun mode d’exécution.

## Est-ce sûr ?

Avec l’exécution en place, une instruction `RUN` a les mêmes pouvoirs que le script du job CI : elle s’exécute dans le même conteneur et peut atteindre le même jeton et les mêmes variables. C’est moins d’isolation que ce que Docker donne à chaque `RUN`, et beaucoup plus que ce qu’un runner privilégié donne au job entier.

| Configuration | Ce qu’un `RUN` malveillant peut atteindre |
|---|---|
| Runner privilégié, Docker-in-Docker | Le nœud, puis les autres pods du nœud |
| Socket Docker monté | Le nœud |
| **Flashbake, en place** | Le conteneur du job : son jeton, ses variables et les identifiants du registre |
| **Flashbake, isolé** | Le bac à sable de ce `RUN` |

Utilisez l’exécution en place pour des Dockerfiles et des images de base auxquels vous faites autant confiance qu’au script du job, dans un conteneur détruit après le job. Ne l’utilisez pas pour les merge requests venant de forks, ni pour un service de build partagé entre plusieurs clients. Dans ces cas, utilisez l’exécution isolée.

## Compatibilité

| Domaine | Pris en charge |
|---|---|
| Contextes | Dossier, entrée standard, archive tar, Git, HTTP(S), `--build-context`, `.dockerignore` |
| Étapes | `FROM`, `scratch`, `--target`, `COPY --from`, `ONBUILD`, étapes indépendantes en parallèle |
| Fichiers | `COPY` et `ADD` avec `--chown`, `--chmod`, `--link`, `--exclude`, `--parents`, `--checksum`, heredocs, archives, URL, Git |
| Commandes | `RUN` en forme shell, JSON ou heredoc, `SHELL`, `USER`, `--network`, montages de type `cache`, `secret`, `ssh`, `bind` et `tmpfs` |
| Configuration | `ARG`, `ENV`, `LABEL`, `WORKDIR`, `ENTRYPOINT`, `CMD`, `EXPOSE`, `VOLUME`, `HEALTHCHECK`, `STOPSIGNAL` |
| Sorties | Registre, stockage local, archive OCI, archive Docker, dossier local, moteur Docker (`--load`), annotations, SBOM, provenance |
| Cache | `--cache-from` et `--cache-to` avec un registre, un dossier, S3 ou GitHub Actions |
| Plateformes | Linux amd64, arm64, arm/v7, 386, ppc64le, s390x, riscv64. Images Windows : instructions de fichiers et de configuration uniquement |
| Registres | Identifiants Docker, miroirs, certificats privés, nouvelles tentatives, montage de blobs entre dépôts |

`flashbake build --check` valide un Dockerfile sans l’exécuter. Flashbake peut aussi confier un build à BuildKit quand il rencontre une syntaxe qu’il ne prend pas en charge et que BuildKit est installé. Définissez `FLASHBAKE_ENGINE=native` pour obtenir une erreur à la place.

## Limites

- **Expérimental.** La version 0.1.0 vise des environnements de confiance, à un seul utilisateur.
- **Exécution en place.** Une plateforme par job. Pas de limite CPU ou mémoire par `RUN` (`--memory`, `--cpus` et `--device` sont refusés ; les limites du conteneur s’appliquent). Les `RUN` d’étapes différentes s’exécutent l’un après l’autre. `RUN --mount` est émulé : un montage de cache est un dossier déplacé à l’aller et au retour, un montage `bind` est une copie.
- **macOS.** Uniquement une machine de développement. `RUN` nécessite Linux.
- **Images Windows.** Flashbake écrit leurs couches mais ne peut pas exécuter leurs commandes.
- **Pas identique à BuildKit au bit près.** Le contenu des images est équivalent, mais les digests, l’historique et les dates diffèrent. Flashbake a ses propres clés de cache et ne peut pas lire un cache BuildKit.
- **Stockage local.** Il grossit jusqu’à ce que vous lanciez `flashbake prune`.

## Documentation

- [Guide pratique](docs/guide.fr.md) : installation, lien `docker`, image CI, compression, réglages mémoire, tests
- [Référence du moteur](docs/native.md) : plateformes, registres, contextes, montages, cache partagé, exports
- [Exécution en place](docs/pod-mode.md) : conception, modèle de sécurité, écarts avec Docker
- [Mesures](benchmarks/README.fr.md) : méthodes, données brutes, scripts de reproduction

## Compiler depuis les sources

```sh
# Le binaire, sous Linux ou macOS
cargo build --release --locked

# Le binaire statique et l'image CI, sous Linux
target="$(uname -m)-unknown-linux-musl"
rustup target add "$target"
env "CC_$(echo "$target" | tr - _)=musl-gcc" cargo build --release --locked --target "$target"
mkdir -p target/pod-image
cp "target/$target/release/flashbake" target/pod-image/
docker build -t flashbake:ci -f ci/Dockerfile.pod target/pod-image

# Tests
cargo test --release --locked
python3 scripts/test-pod.py flashbake:ci   # exécution en place, dans des conteneurs jetables
./scripts/test-linux.sh                    # exécution isolée, sous Linux
```

Le binaire statique nécessite `musl-tools`. Le test de l’image CI utilise Docker uniquement pour créer les conteneurs jetables.
