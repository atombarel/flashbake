# Flashbake

[English](README.md) · [Benchmarks](benchmarks/README.fr.md) · [Documentation](#documentation)

**Un builder d’images OCI rapide, pour les Dockerfiles que vous avez déjà. Un seul binaire, pas de démon Docker, pas de runner privilégié.**

Flashbake lit un Dockerfile, l’exécute et publie une image OCI standard dans n’importe quel registre. Un pod Kubernetes ordinaire, non privilégié, lui suffit. Dans ce même pod, Docker-in-Docker exigerait `privileged: true` et BuildKit rootless ne démarre pas.

- **Rapide.** La médiane la plus basse dans les 24 scénarios mesurés face à BuildKit, Kaniko et Docker-in-Docker : jusqu’à 6× plus rapide sur un premier build, 3 à 40× après une modification du code, 2 à 5× quand rien n’a changé. Et le pic mémoire le plus bas sur chaque cas.
- **Sans privilèges.** `RUN` fonctionne dans un conteneur CI par défaut : pas de démon, pas de socket Docker, pas de user namespaces.
- **Compatible.** Builds multi-stage, `RUN --mount`, `COPY --link`, heredocs, arguments de build et options de `docker build`. Il répond même au nom `docker`.
- **Standard.** Publication dans un registre, archives OCI et Docker, index multi-plateformes, cache de registre, SBOM et provenance.

> **État :** 0.1.2, expérimental. Testé sur Linux amd64 et arm64.

## Benchmarks

Secondes pour construire et publier : **Flashbake** face au plus rapide de BuildKit, Kaniko et Docker-in-Docker sur le même Dockerfile. Chaque build tourne seul dans un pod Kubernetes neuf, comme sur un runner CI éphémère. Médiane de trois builds.

| Cas | Premier build | Après une modification du code | Rien n’a changé |
|---|---:|---:|---:|
| Node.js avec `npm ci` | **2,9** contre 7,0 | **0,15** contre 4,1 | **0,07** contre 0,33 |
| Go, multi-stage vers distroless | **7,1** contre 19,5 | **7,3** contre 19,8 | **0,16** contre 0,45 |
| Python avec `pip` | **2,8** contre 5,7 | **0,09** contre 2,7 | **0,06** contre 0,29 |
| Debian avec `apt-get` | **14,8** contre 16,8 | **0,10** contre 4,1 | **0,06** contre 0,21 |
| Application Node.js déjà compilée, `COPY` seulement | **7,9** contre 49,8 | **3,9** contre 53,7 | **3,7** contre 7,2 |
| Site statique, multi-stage | **0,21** contre 0,70 | **0,21** contre 0,68 | **0,06** contre 0,20 |

Pour les deux dernières colonnes, le cache de build est stocké dans le registre. Flashbake et Kaniko tournaient dans des pods non privilégiés par défaut ; BuildKit et Docker-in-Docker ont eu besoin de pods privilégiés. Avec `COPY --link` ajouté au Dockerfile, BuildKit construit l’application Node.js déjà compilée en 28,6 s, puis en 25,0 s après une modification du code.

Mesuré le 20 décembre 2026 au commit `83686fa`, sur un nœud de 12 cœurs et 32 Go (RKE2, containerd). Ces chiffres valent pour des pods CI jetables : sur un poste qui garde un démon chaud et un cache local, Docker reconstruit certains projets plus vite. [Les 444 builds, la méthode, les réserves et la reproduction](benchmarks/README.fr.md).

## Démarrage rapide

**Ubuntu 26.04 et 24.04** — Pour les builds avec `RUN`, privilégiez le [paquet Ubuntu](docs/ubuntu.md). Il installe `crun`, `uidmap` et le profil AppArmor de `/usr/bin/flashbake`. Le script ci-dessous installe uniquement le binaire.

Installez le binaire pour Linux (Intel et ARM64) dans `~/.local/bin`. Le script vérifie le SHA-256 et la version avant de remplacer le binaire existant.

```sh
curl -fsSL https://github.com/atombarel/flashbake/releases/latest/download/install.sh | sh
export PATH="$HOME/.local/bin:$PATH"
flashbake --version
```

Pour figer une version, remplacez `latest/download` par `download/v0.1.2`. Les [binaires et sommes de contrôle](https://github.com/atombarel/flashbake/releases/latest) sont aussi disponibles séparément.

```sh
git clone https://github.com/atombarel/flashbake.git
cd flashbake
flashbake build -t demo:hello -o type=oci,dest=hello.tar examples/hello
flashbake inspect demo:hello

# Construire et publier. Les identifiants viennent de ~/.docker/config.json ou de $DOCKER_CONFIG
flashbake build --push -t registry.example.com/equipe/app:1.0 .
```

L’[exemple](examples/hello/Dockerfile) n’a pas de `RUN` : il fonctionne sous Linux sans rien installer d’autre.

## GitHub Actions

```yaml
- uses: docker/login-action@v3
  with:
    registry: ghcr.io
    username: ${{ github.actor }}
    password: ${{ secrets.GITHUB_TOKEN }}
- uses: atombarel/flashbake@v0.1.2
  with:
    push: true
    tags: ghcr.io/${{ github.repository }}:${{ github.sha }}
    cache-from: type=gha
    cache-to: type=gha,mode=max
```

Les entrées portent les noms de `docker/build-push-action`, et aucun builder ne doit démarrer avant. Sur les runners Linux, `RUN` s’exécute dans un bac à sable. Pour lancer `flashbake` dans vos propres étapes, utilisez `atombarel/flashbake/setup@v0.1.2`, qui l’installe et vérifie le runner. Lisez [GitHub Actions](docs/github-actions.md) (en anglais).

## CI Kubernetes sans pod privilégié

Ce montage remplace un service Docker-in-Docker ou un job Kaniko. Définissez `FLASHBAKE_CI_IMAGE` sur `ghcr.io/atombarel/flashbake:0.1.2-ci`. Le job GitLab n’a alors besoin d’aucun service, d’aucun socket et d’aucun réglage particulier du runner.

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

Le conteneur du job doit tourner en root avec les capacités par défaut, ce qui est le réglage par défaut d’un pod Kubernetes. Les identifiants sont écrits après le build : ils ne sont donc pas sur le disque pendant que les commandes du Dockerfile s’exécutent. Écrivez-les avant si votre image de base est privée. Un [job complet](ci/gitlab-ci.yml) est fourni. Lisez [Runtimes et sécurité](#runtimes-et-sécurité) avant d’activer ce montage sur un projet.

Un runner neuf démarre avec un disque vide : gardez le cache de build dans le registre, à côté de l’image.

```sh
flashbake build --push -t "$IMAGE" \
  --cache-from type=registry,ref="$CI_REGISTRY_IMAGE/cache" \
  --cache-to type=registry,ref="$CI_REGISTRY_IMAGE/cache",mode=max .
```

Les étapes inchangées sont sautées et les couches inchangées ne sont pas renvoyées. Un dossier local, S3 et le cache de GitHub Actions fonctionnent aussi. Dans un conteneur CI non privilégié, l’export du cache demande `FLASHBAKE_POD_CACHE_WRITE=1`. Ne le définissez que sur les branches protégées : un job qui peut écrire le cache peut modifier ce que construisent les jobs suivants.

## Remplacer `docker build` sans rien changer

Flashbake répond au nom `docker`. Placez un lien vers lui en tête de votre `PATH`, et vos scripts continuent de fonctionner.

```sh
mkdir -p ~/.local/lib/flashbake
ln -s "$(command -v flashbake)" ~/.local/lib/flashbake/docker
export PATH="$HOME/.local/lib/flashbake:$PATH"

docker build -t app:dev .
```

`docker build`, `docker buildx build` et `docker image build` vont à Flashbake, toutes les autres commandes au vrai client Docker. Si un moteur Docker est présent, l’image y est chargée : `docker run app:dev` fonctionne ensuite.

## Autres recettes

```sh
# Sans root sur une machine Linux : chaque RUN a sa propre sandbox
sudo apt install "./flashbake-linux-$(dpkg --print-architecture).deb"
flashbake build -t app:dev .

# Un index d'images pour deux architectures
flashbake build --platform linux/amd64,linux/arm64 --push -t registry.example.com/equipe/app:1.0 .

# Une archive OCI, une archive pour `docker load`, ou les fichiers de la dernière étape
flashbake build -o type=oci,dest=image.tar .
flashbake build -o type=docker,dest=image.tar -t app:dev .
flashbake build -o type=local,dest=out .

# Valider un Dockerfile sans l'exécuter
flashbake build --check .
```

Un `RUN` pour une autre architecture demande QEMU (`binfmt_misc`) et le runtime sandbox. Dans un conteneur CI non privilégié, construisez une plateforme par job.

## Runtimes et sécurité

Flashbake choisit un runtime au premier `RUN` absent du cache. Les Dockerfiles sans `RUN` n’en ont pas besoin.

| Runtime | Choisi quand | Où s’exécute un `RUN` | Ce qu’un `RUN` malveillant peut atteindre |
|---|---|---|---|
| Sandbox | Le noyau autorise les user namespaces et mount namespaces : postes de travail, machines virtuelles, pods avec `hostUsers: false` | Dans son propre conteneur OCI, lancé avec `crun` | Cette sandbox |
| En place | Les namespaces sont interdits, et Flashbake tourne en root dans un conteneur jetable issu de l’image CI | Dans le système de fichiers du conteneur du job lui-même, comme avec Kaniko | Le conteneur du job : son jeton, ses variables et les identifiants du registre |

À titre de comparaison, un runner privilégié avec Docker-in-Docker ou un socket Docker monté donne le nœud à un `RUN` malveillant.

En place, Flashbake remplace le système de fichiers racine du conteneur du job par celui de l’étape de build, lance la commande comme un processus ordinaire, puis enregistre les fichiers modifiés dans une couche OCI. Ses propres fichiers restent sous `/flashbake`. Un `RUN` a donc les mêmes pouvoirs que le script du job. Réservez ce runtime aux Dockerfiles et aux images de base auxquels vous faites autant confiance qu’à ce script, dans un conteneur détruit après le job. Pour les merge requests venant de forks ou pour un service de build partagé entre plusieurs clients, utilisez le runtime sandbox.

Hors de son image CI, Flashbake refuse le runtime en place, sauf si vous définissez `FLASHBAKE_RUNTIME=pod` et `FLASHBAKE_POD_EPHEMERAL=1`. Il le refuse toujours sur une machine dont le premier processus est `systemd` ou `init`. Si aucun runtime n’est disponible, le build s’arrête avec une explication.

## Ce qui est pris en charge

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
| Registres | Identifiants Docker, miroirs, certificats privés, retries, montage de blobs entre dépôts |

Quand Flashbake rencontre une syntaxe qu’il ne prend pas en charge et que BuildKit est installé, il lui confie le build. Définissez `FLASHBAKE_ENGINE=native` pour obtenir une erreur à la place.

## Limites

- **Expérimental.** La version 0.1.2 vise des environnements de confiance, à un seul utilisateur.
- **Runtime en place.** Une plateforme par job. Pas de limite CPU ou mémoire par `RUN` : `--memory`, `--cpus` et `--device` sont refusés, et les limites du conteneur s’appliquent. Les `RUN` d’étapes différentes s’exécutent l’un après l’autre. `RUN --mount` est émulé : un montage de cache est un dossier déplacé à l’aller et au retour, un montage `bind` est une copie.
- **macOS et Windows.** macOS n’est qu’une machine de développement : `RUN` demande Linux. Flashbake écrit les couches des images Windows mais ne peut pas exécuter leurs commandes.
- **Pas identique à BuildKit au bit près.** Le contenu des images est équivalent, mais les digests, l’historique et les dates diffèrent. Flashbake a ses propres clés de cache et ne peut pas lire un cache BuildKit.
- **Stockage local.** Il grossit jusqu’à ce que vous lanciez `flashbake prune`.

## Documentation

[GitHub Actions](docs/github-actions.md) · [Image CI versionnée](docs/ci-image.md) · [Authentification cloud](docs/cloud-auth.md) · [Migration depuis Kaniko](docs/kaniko.md) · [Snapshots et exclusions](docs/snapshots.md)

- [Compatibilité Dockerfile](compat/README.md) · [Résultats par projet](https://atombarel.github.io/flashbake/) · Comparaison de BuildKit et Flashbake natif sous Linux amd64 et arm64
- [Benchmarks](benchmarks/README.fr.md) : tous les résultats, la méthode, les données brutes, les scripts de reproduction
- [Guide pratique](docs/guide.fr.md) : installation, lien `docker`, image CI, compression, réglages mémoire, tests
- [Référence du moteur](docs/native.md) : plateformes, registres, contextes, montages, cache partagé, exports
- [Runtime en place](docs/pod-mode.md) : conception, modèle de sécurité, écarts avec Docker

## Compiler depuis les sources

```sh
# Le binaire, sous Linux
cargo build --release --locked

# Le binaire statique et l'image CI, sous Linux (demande musl-tools et Docker)
target="$(uname -m)-unknown-linux-musl"
rustup target add "$target"
env "CC_$(echo "$target" | tr - _)=musl-gcc" cargo build --release --locked --target "$target"
mkdir -p target/pod-image
cp "target/$target/release/flashbake" target/pod-image/
ci/build-pod.sh flashbake:ci target/ci.tar
docker load -i target/ci.tar

# Tests
cargo test --release --locked
python3 scripts/test-pod.py flashbake:ci   # runtime en place, dans des conteneurs Docker jetables
./scripts/test-linux.sh                    # runtime sandbox, sous Linux
```

## Contribuer et sécurité

Signalez un Dockerfile que BuildKit construit et pas Flashbake avec le [formulaire d’incompatibilité](https://github.com/atombarel/flashbake/issues/new?template=dockerfile-incompatibility.yml). Lisez [CONTRIBUTING.md](CONTRIBUTING.md) pour compiler, tester et ajouter un cas de compatibilité. Signalez les vulnérabilités en privé, comme le décrit [SECURITY.md](SECURITY.md).

## Licence

Flashbake est distribué sous [licence Apache 2.0](LICENSE). Voir [NOTICE](NOTICE).
