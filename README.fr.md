# Flashbake

[English](README.md) · [Mesures](benchmarks/README.fr.md) · [Documentation](#documentation)

**Construisez vos images de conteneur à partir de vos Dockerfiles existants, rapidement, sans démon Docker et sans runner CI privilégié.**

Flashbake est un seul binaire. Il lit un Dockerfile, l’exécute et publie une image OCI standard dans n’importe quel registre. Il fonctionne dans un pod Kubernetes ordinaire, là où Docker-in-Docker exige `privileged: true` et où BuildKit rootless ne démarre pas.

- **Il fonctionne là où Docker ne peut pas.** Les instructions `RUN` s’exécutent dans un conteneur CI par défaut, non privilégié : sans démon, sans socket Docker, sans espaces de noms utilisateur.
- **Il est rapide.** Sur six cas mesurés sous Kubernetes, Flashbake obtient la médiane la plus basse dans les 24 scénarios : un premier build est jusqu’à 6 fois plus rapide qu’avec BuildKit, Kaniko ou Docker-in-Docker, une reconstruction après modification du code 3 à 40 fois plus rapide, et un build sans changement avec cache de registre 2 à 5 fois plus rapide que le meilleur d’entre eux.
- **Votre Dockerfile ne change pas.** Les builds multi-étapes, `RUN --mount`, `COPY --link`, les heredocs et les arguments de build sont pris en charge, avec les options de `docker build`.
- **Le résultat est standard.** Images OCI, publication dans un registre, archives OCI et Docker, index multi-plateformes, attestations SBOM et de provenance.

> **État du projet.** Version 0.1.0, expérimentale. Testée sur Linux amd64 et arm64. Sous macOS, Flashbake construit les images dont le Dockerfile ne contient pas de `RUN`.

## Quelle vitesse ?

Six cas, construits et publiés sur un cluster Kubernetes. Chaque build s’exécute seul dans un pod neuf, comme sur un runner CI éphémère. Les temps sont la médiane de trois builds, en secondes. Flashbake et Kaniko s’exécutaient dans des pods non privilégiés par défaut. BuildKit et Docker-in-Docker ont nécessité des pods privilégiés sur ce cluster.

### Premier build, rien en cache

| Cas | Flashbake | BuildKit | Kaniko | Docker-in-Docker |
|---|---:|---:|---:|---:|
| Node.js avec `npm ci` | **2,9** | 7,0 | 7,0 | 7,4 |
| Go, multi-étapes vers distroless | **7,1** | 22,4 | 25,7 | 19,5 |
| Python avec `pip` | **2,8** | 5,7 | 5,7 | 6,3 |
| Debian avec `apt-get` | **14,8** | 16,8 | 19,0 | 19,9 |
| Application Node.js déjà construite, `COPY` seulement | **7,9** | 49,8 | 56,1 | 62,3 |
| Site statique, multi-étapes | **0,21** | 0,70 | 0,70 | 0,91 |

### Après une modification du code, avec le cache dans le registre

| Cas | Flashbake | BuildKit | Kaniko | Docker-in-Docker |
|---|---:|---:|---:|---:|
| Node.js avec `npm ci` | **0,15** | 4,9 | 4,1 | 7,2 |
| Go, multi-étapes vers distroless | **7,3** | 21,2 | 25,7 | 19,8 |
| Python avec `pip` | **0,09** | 3,2 | 2,7 | 6,3 |
| Debian avec `apt-get` | **0,10** | 4,1 | 6,8 | 20,1 |
| Application Node.js déjà construite, `COPY` seulement | **3,9** | 53,7 | 63,6 | 60,8 |
| Site statique, multi-étapes | **0,21** | 0,68 | 0,69 | 0,91 |

### Rien n’a changé, avec le cache dans le registre

| Cas | Flashbake | BuildKit | Kaniko | Docker-in-Docker |
|---|---:|---:|---:|---:|
| Node.js avec `npm ci` | **0,07** | 0,33 | 4,0 | 7,1 |
| Go, multi-étapes vers distroless | **0,16** | 0,45 | 14,9 | 19,5 |
| Python avec `pip` | **0,06** | 0,29 | 2,9 | 5,9 |
| Debian avec `apt-get` | **0,06** | 0,21 | 6,8 | 20,2 |
| Application Node.js déjà construite, `COPY` seulement | **3,7** | 7,2 | 63,6 | 61,2 |
| Site statique, multi-étapes | **0,06** | 0,20 | 0,36 | 0,89 |

Docker-in-Docker n’a aucun cache d’un pod à l’autre : sa colonne correspond au même build dans les trois tableaux. Dans le premier tableau, BuildKit exporte aussi son cache. Avec `COPY --link` sur les deux instructions, BuildKit construit l’application Node.js déjà construite en 28,6 s la première fois et en 25,0 s après une modification du code.

Mesuré le 20 décembre 2026 au commit `83686fa` (concurrents mesurés sur le même nœud à `d73cc73`) : un nœud Kubernetes (RKE2, containerd), 12 cœurs, 32 Go, volume réseau sur SSD, sans limite CPU. [Les 444 builds, les méthodes et la reproduction](benchmarks/README.fr.md).

### Compromis et limites

- **Debian avec `apt-get`, premier build.** Flashbake n’a que 12 % d’avance sur BuildKit : le temps est celui d’`apt-get` lui-même.
- **Le cache de registre n’est pas totalement gratuit.** Sur l’exemple Go, une modification du code invalide la compilation et réexporte le cache compressé de l’étape intermédiaire : 7,3 s avec le cache contre 7,0 s sans.
- **Niveau de compression contre vitesse.** Sur l’application Node.js déjà construite, Flashbake publie 324 Mo de couches (contre 445 Mo avant déduplication des fichiers `COPY` inchangés) là où Docker-in-Docker en publie 310 Mo (BuildKit `--link` 416 Mo, Kaniko 463 Mo), car Flashbake compresse par défaut en gzip niveau 2.
- **Un démon Docker chaud et durable.** Ces chiffres valent pour des pods CI jetables. Sur un poste qui conserve son démon et son cache local, Docker reconstruit certains projets plus vite.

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
