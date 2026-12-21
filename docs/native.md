# Référence du moteur natif

`FLASHBAKE_ENGINE=native` impose le moteur Rust pendant les essais. Les commandes de ce guide utilisent le binaire `flashbake` directement. Pour le raccourci `docker build`, consulter le [guide de démarrage](guide.fr.md#reprendre-les-commandes-docker-existantes).

## Plateformes et registres

`--platform` accepte une liste séparée par des virgules ou plusieurs occurrences avec `build` et `pull`. Les plateformes incluent `linux/amd64`, `linux/386`, `linux/arm/v6`, `linux/arm/v7`, `linux/arm64`, `linux/ppc64le`, `linux/s390x`, `linux/riscv64` et `windows/amd64`. L’architecture de la machine est utilisée par défaut. `DOCKER_DEFAULT_PLATFORM` change la valeur par défaut de `build`.

```sh
flashbake pull --platform linux/arm/v7,linux/arm64 --no-unpack alpine:3.22
flashbake build --platform linux/arm/v7 --platform linux/arm64 \
  -t demo:arm -o type=oci,dest=arm.tar examples/hello
flashbake inspect --platform linux/arm/v7 demo:arm
flashbake load -i arm.tar --platform linux/arm64 -t demo:one
```

Le sélecteur tient compte de `variant` et de `os.version` dans les index OCI et les listes Docker, y compris les index imbriqués. `arm` sans variante désigne `arm/v7` et `arm64` correspond aussi à `arm64/v8`. Une version demandée doit correspondre exactement. Les formes `'windows(10.0.20348.1)/amd64'` et `windows/amd64@10.0.20348.1` sont équivalentes. Omettre la version pour sélectionner la première image compatible. Les fichiers d’une couche Windows vont sous `Files/`, avec le répertoire `Hives/` et les attributs Windows. Les chemins de l’image utilisent le lecteur `C:`. Le moteur natif ne démarre pas de processus Windows.

Le registre utilise les identifiants du client Docker. HTTPS est le choix par défaut. Les adresses de bouclage `localhost`, `127.0.0.1` et `[::1]` utilisent HTTP en l’absence de configuration TLS. `FLASHBAKE_REGISTRY_CONFIG` désigne un fichier JSON dont chaque clé est un hôte, port compris si nécessaire.

```json
{
  "docker.io": {
    "mirrors": ["mirror.example.org/dockerhub"],
    "retries": 3
  },
  "mirror.example.org": {
    "certs_dir": "/etc/flashbake/mirror"
  },
  "registry.example.org:5000": {
    "http": true,
    "retries": 2
  }
}
```

- Les miroirs de lecture sont essayés dans l’ordre avant l’origine. Chaque hôte utilise ses propres certificats et identifiants. Les envois ciblent toujours le registre nommé par l’utilisateur.
- `FLASHBAKE_REGISTRY_MIRRORS=docker.io=mirror.example.org/dockerhub` et `FLASHBAKE_INSECURE_REGISTRIES=registry.example.org:5000` acceptent des listes séparées par des virgules. Le second active HTTP en clair. `"insecure": true` conserve TLS avec vérification du certificat désactivée. Réserver ces réglages aux environnements de test isolés.
- Sans `certs_dir`, les certificats sont lus dans `$FLASHBAKE_CERTS_DIR/HOTE` si cette variable est définie. Sinon le moteur consulte `$DOCKER_CONFIG/certs.d/HOTE` ou `~/.docker/certs.d/HOTE`, puis `/etc/docker/certs.d/HOTE`. Utiliser des fichiers CA `*.crt` et au maximum une paire client `nom.cert` et `nom.key` au format PEM.
- Les erreurs transitoires entraînent jusqu’à trois nouvelles tentatives par défaut, avec un délai croissant. `retries` accepte zéro pour les désactiver et est plafonné à huit.
- Lors d’un envoi, le moteur vérifie la présence de chaque blob. S’il connaît un autre dépôt sur le même registre qui contient ce blob, il tente un montage inter-dépôts avant le transfert des octets.

## Contextes et fichiers

```sh
tar -C examples/hello -czf - . | flashbake build -t demo:stdin -
printf 'FROM scratch\nCOPY message /copie\n' | flashbake build -f - -o copie examples/hello
printf 'FROM scratch\nCOPY --from=assets /message /import\n' | \
  flashbake build --build-context assets=examples/hello -f - -o importe examples/multistage
```

Un contexte `-` peut contenir un tar ou un Dockerfile seul. Un Dockerfile seul dispose d’un contexte vide. `-f -` lit le Dockerfile sur l’entrée standard et exige un contexte distinct. Les contextes, les archives `ADD` et les fichiers de `flashbake load` peuvent être bruts ou compressés avec gzip, bzip2, xz ou zstd. Une URL HTTP(S) peut servir d’archive ou de Dockerfile.

Les dépôts Git utilisent `git` sur le contrôleur. Les formes reconnues incluent `https://hote/projet.git#branche:sous-dossier`, `ssh://git@hote/projet.git` et `git+https://hote/projet?branch=main&subdir=app&checksum=COMMIT`. Placer l’URL entre guillemets dans le shell. La révision peut être fournie par `branch`, `tag` ou `ref`. `checksum` vérifie le préfixe du commit, avec un minimum de sept caractères hexadécimaux. Le répertoire `.git` est retiré par défaut. `--build-arg BUILDKIT_CONTEXT_KEEP_GIT_DIR=1` le conserve pour un contexte. Éviter les identifiants dans les URL, en particulier si `.git` est conservé.

`--build-context NOM=SOURCE` accepte aussi `docker-image://REGISTRE/IMAGE:TAG` ou `oci-layout:///chemin/vers/layout`. Utiliser `NOM` dans `FROM`, `COPY --from` ou un montage `from=`. Un contexte HTTP nommé doit être une archive.

```dockerfile
# syntax=docker/dockerfile:1
FROM scratch
ARG VERSION=dev
WORKDIR /app
COPY --parents --exclude=*.tmp --chmod=u=rw,g=r,o= ./src/./public/ ./
COPY <<TEXT /version
${VERSION:=dev}
TEXT
ADD archive.tar.gz /app/
ONBUILD COPY config.json /app/config.json
```

`COPY --parents` conserve les répertoires à partir de `/./` si ce pivot est présent. Les exclusions de `COPY` et `ADD` sont répétables. Les règles de `.dockerignore` s’appliquent dans l’ordre et les exceptions commencent par `!`. `--chown=utilisateur` recherche le groupe principal dans le fichier `/etc/passwd` de l’image. Une valeur numérique sans entrée utilise le même nombre comme GID.

`ADD` reconnaît les archives locales par leur contenu. `--unpack=false` conserve le fichier. Les téléchargements HTTP restent des fichiers sauf avec `--unpack=true`. `--checksum=sha256:…` vérifie le contenu HTTP et permet de réutiliser un téléchargement vérifié hors ligne. Sans empreinte, les requêtes conditionnelles utilisent `ETag` et `Last-Modified` si le serveur les fournit. Pour Git, `ADD --keep-git-dir=true` inclut les métadonnées du dépôt.

Les liens physiques, les FIFO et les attributs étendus pris en charge sont conservés dans les couches. Les archives et les copies entre étapes peuvent aussi transporter les périphériques bloc et caractère sans privilèges particuliers. Créer le nœud réel pour un `RUN` ou une sortie `local` requiert les droits nécessaires sur le système de fichiers de destination. Les permissions setuid et setgid et les capacités Linux restent dans les archives, sans être activées sur la machine hôte par l’export local.

Les heredocs de `COPY` et `ADD` acceptent un délimiteur cité pour conserver les variables littérales. `RUN` accepte un corps shell, un interpréteur en première ligne avec `#!` ou une commande qui lit une ou plusieurs redirections. Les instructions `ONBUILD` sont stockées dans la configuration du parent. Elles s’exécutent une fois au début de l’étape enfant avec son contexte.

## Worker Linux

`FLASHBAKE_RUNTIME=auto` privilégie `crun` si le test des espaces de noms réussit. Sinon, le [mode pod](pod-mode.md) peut exécuter les `RUN` en root dans un conteneur jetable qui satisfait les garde-fous. Il remplace la racine du conteneur. Pour imposer un moteur local, choisir `FLASHBAKE_RUNTIME=crun` ou `FLASHBAKE_RUNTIME=pod`.

Le worker OCI utilise `crun`, `unshare` et OverlayFS. Préférer un compte non privilégié avec les plages d’UID et de GID décrites dans le [guide pratique](guide.fr.md#essayer-sur-linux-x86-64). `FLASHBAKE_JOBS` limite le nombre d’étapes indépendantes en parallèle. Par défaut le moteur utilise jusqu’à quatre processeurs disponibles. Chaque branche dispose de son propre worker et de son propre plafond de tmpfs.

Depuis macOS ou une autre machine Linux, `FLASHBAKE_WORKER` peut désigner un exécutable local de confiance. Il reçoit un seul argument `worker` et doit lancer la même version de Flashbake sous Linux. Cet exemple suppose que le nom `builder` est déjà configuré dans SSH.

```sh
cat >linux-worker <<'EOF'
#!/bin/sh
exec ssh -T builder /usr/local/bin/flashbake "$@"
EOF
chmod 700 linux-worker
FLASHBAKE_WORKER="$PWD/linux-worker" flashbake build --network=none \
  --platform linux/amd64 -t demo:remote examples/multistage
```

Réserver stdin et stdout au protocole binaire. Les journaux passent sur stderr. Le transport doit authentifier le worker et protéger les échanges. Il reçoit la commande, les variables, les secrets demandés et les couches manquantes, y compris les entrées des montages. Le contrôleur vérifie les empreintes des couches de réponse. Le worker conserve son propre stockage. Ne jamais exposer `flashbake worker` directement à des clients non fiables.

Pour une architecture étrangère, privilégier un gestionnaire `binfmt_misc` déjà installé sur le worker. Le moteur peut également monter un binaire `qemu-ARCH-static` disponible dans le `PATH` du worker ou indiqué par une variable telle que `FLASHBAKE_QEMU_ARM=/usr/local/bin/qemu-arm-static`. Ce mode explicite lance le premier exécutable. Les programmes qui invoquent d’autres exécutables étrangers peuvent nécessiter `binfmt_misc`. Flashbake ne modifie pas les gestionnaires du noyau.

`BUILDPLATFORM`, `BUILDOS`, `BUILDARCH`, `BUILDVARIANT`, `BUILDOSVERSION` et leurs équivalents `TARGET…` sont disponibles dans les `FROM`. Redéclarer l’argument par `ARG` dans une étape pour l’utiliser dans ses commandes. Les arguments de proxy `HTTP_PROXY`, `HTTPS_PROXY`, `FTP_PROXY`, `ALL_PROXY` et `NO_PROXY`, ainsi que leurs formes minuscules, sont injectés depuis la configuration du client Docker ou `--build-arg`. Les valeurs implicites sont exclues des clés de cache. Déclarer explicitement un `ARG` de proxy l’intègre aux variables ordinaires de l’étape.

## Montages et limites

```dockerfile
FROM alpine:3.22 AS initial
RUN mkdir /seed && echo initial >/seed/value
FROM alpine:3.22
WORKDIR /app
RUN --mount=type=bind,source=.,target=src \
    --mount=type=cache,from=initial,source=/seed,target=cache,id=demo,sharing=locked \
    --mount=type=tmpfs,target=tmp,size=8m \
    --mount=type=secret,id=token,env=TOKEN,required \
    test -n "$TOKEN" && test -f src/Dockerfile && cp cache/value /result
```

```sh
flashbake build --network=none --secret id=token,env=BUILD_TOKEN \
  --shm-size=128m --ulimit nofile=1024:2048 \
  --add-host service.test=192.0.2.10 -t demo:mounts .
```

Les destinations relatives utilisent `WORKDIR`. Les liens symboliques sont résolus dans la racine de l’image. Les cibles qui recouvrent des montages du runtime sont refusées.

| Type | Comportement |
| --- | --- |
| `bind` | Contexte courant ou `from=`, sous-chemin `source=`. Lecture seule par défaut. Avec `rw` les modifications restent temporaires. |
| `cache` | `id`, `uid`, `gid`, `mode` et `sharing=shared\|locked\|private`. `from` et `source` initialisent le cache à sa première utilisation. Le mode privé sépare les écritures concurrentes. |
| `tmpfs` | Stockage temporaire en mémoire, avec `size` optionnel. |
| `secret` | `--secret id=token,src=chemin` ou `--secret id=token,env=NOM`. La cible par défaut est `/run/secrets/token`. Options `target`, `env`, `required`, `uid`, `gid` et `mode`. |
| `ssh` | `--ssh default` utilise `SSH_AUTH_SOCK`. `--ssh nom=chemin` accepte un socket ou une clé utilisable sans interaction. Avec un worker distant, transférer l’agent par le transport et utiliser `--ssh nom`. |

Les montages sont retirés avant la production de la couche. Une commande qui copie un secret dans un autre fichier ou l’imprime peut néanmoins le divulguer. Le contenu d’un secret n’invalide pas le cache. Utiliser `--no-cache-filter nom-etape` pour recalculer une étape après une rotation.

- `--add-host` accepte IPv4, IPv6 et `host-gateway`. Le worker résout sa propre passerelle. `--shm-size` règle `/dev/shm`, qui vaut 64 Mio par défaut.
- `--cpus=0.5 --memory=512m --pids-limit=128` requiert des contrôleurs cgroup accessibles à `crun`. `FLASHBAKE_CGROUP_PARENT` choisit le répertoire parent dans la hiérarchie du worker.
- Le mode `RUN --security=sandbox` active le profil seccomp interne. Comme BuildKit, il garde `CAP_NET_RAW` et `CAP_MKNOD` et autorise les exécutables setuid (`sudo` après `USER`). `--security-opt=no-new-privileges` les interdit. `--security-opt=seccomp=chemin.json` charge un profil OCI. `seccomp=unconfined` désactive ce filtre.
- `RUN --security=insecure` exige `--allow security.insecure`. Le worker peut alors accorder des capacités supplémentaires dans les limites de ses propres droits. Réserver cette option aux builds de confiance.
- `RUN --device=vendor.example/class=nom,required` exige `--allow device=vendor.example/class=nom` ou l’autorisation générale `--allow device`. Les spécifications CDI sont lues sur le worker dans `/etc/cdi` et `/var/run/cdi` ou dans les dossiers séparés par `:` de `FLASHBAKE_CDI_DIR`. Un nœud de périphérique sous `/dev` peut aussi être demandé explicitement.
- `--network=none` a priorité sur le réglage de chaque `RUN`. Le réseau par défaut est celui du worker. `FLASHBAKE_OFFLINE=1` bloque les appels natifs au registre, les téléchargements, les caches distants et le repli BuildKit. Il ne bloque pas le transport vers un worker configuré.

## Cache partagé

Les importateurs et exportateurs utilisent le format de cache Flashbake. Les clés des instructions et les métadonnées intégrées diffèrent de celles de BuildKit. Utiliser le même moteur de part et d’autre et choisir des sources de cache de confiance.

```sh
flashbake build --cache-to type=local,dest=shared,mode=max examples/hello
FLASHBAKE_CACHE="$PWD/other-store" flashbake build \
  --cache-from type=local,src=shared examples/hello

flashbake build -t registry.example.org/app:dev --push \
  --cache-from registry.example.org/app:cache \
  --cache-to type=registry,ref=registry.example.org/app:cache,mode=max \
  --cache-to type=inline .
```

- `mode=min` exporte les étapes dont la couche appartient au résultat. `mode=max` inclut aussi les étapes intermédiaires. Le cache intégré accepte seulement `min`. `--build-arg BUILDKIT_INLINE_CACHE=1` l’active également. Importer une image possédant ce cache avec `--cache-from REGISTRE/IMAGE:TAG`.
- `type=gha,scope=app,version=2` utilise `ACTIONS_RESULTS_URL` et `ACTIONS_RUNTIME_TOKEN`. Les options `url_v2`, `token` et `timeout` permettent de les configurer. Le service crée une nouvelle génération d’index à chaque publication.
- `type=s3,bucket=mon-cache,region=eu-west-1,prefix=ci/,name=app` lit `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` et, si nécessaire, `AWS_SESSION_TOKEN`. Pour un service compatible, ajouter `endpoint_url=https://objets.example.org,use_path_style=true`. Les préfixes des manifestes et des blobs sont réglables par `manifests_prefix` et `blobs_prefix`.
- Un build publié dans un registre (`--push` ou `push=true`) reste paresseux, y compris avec des `RUN` et plusieurs étapes. Les couches de la base et les enregistrements liés d’un cache de registre restent distants. Un cache de registre exporte aussi le catalogue des chemins des couches finales et intermédiaires. Un build entièrement en cache, ou un `COPY` après un `RUN` en cache, ne télécharge ainsi aucune couche. Un `RUN` non caché, un `COPY --from` qui lit les fichiers d’une couche ou une sortie locale récupère en parallèle uniquement les couches dont il a besoin. Une couche invalidée n’est jamais téléchargée. La publication monte les couches depuis leur dépôt d’origine sur le même registre et les télécharge seulement si le montage échoue.
- Les étapes intermédiaires sont construites en tar non compressé. Un cache distant (`registry`, `s3`, `gha`) les compresse en gzip au niveau 2 avant l’envoi, sans changer leur diff ID. `compression-level=0..9` règle ce niveau, `compression=uncompressed` le désactive. Un cache `local` les garde en tar, sauf avec `compression=gzip`. Le cache et l’image sont publiés en parallèle. Vers un même dépôt, ils partagent une seule authentification et chaque blob n’est vérifié qu’une fois.
- Chaque option est répétable. `ignore-error=true` autorise la poursuite en cas d’erreur de transfert. L’absence d’un index de cache est traitée comme un cache vide. `--no-cache` ignore les imports et conserve les montages persistants.

## Export, import et nettoyage

```sh
flashbake build --build-arg SOURCE_DATE_EPOCH=1700000000 \
  --platform linux/amd64,linux/arm64 --sbom --provenance=mode=max \
  --annotation 'manifest[linux/arm64]:org.example.arch=arm64' \
  -o type=oci,dest=release.tar,compression=zstd,rewrite-timestamp=true \
  -o type=local,dest=release-files -t demo:release examples/hello
flashbake load -i release.tar
flashbake inspect demo:release
flashbake prune --dry-run
```

`-o type=image,name=registry.example.org/app:dev,push=true` publie une image. `push-by-digest=true` envoie le manifeste par son empreinte sans modifier le tag distant. `--push` et `--load` portent sur la première sortie et peuvent être combinés. Les sorties qui demandent un fichier distinct doivent utiliser des destinations distinctes. Une seule peut utiliser la sortie standard.

`compression` accepte `gzip`, `uncompressed`, `zstd` et `estargz`. `force-compression=true` convertit également les couches héritées. `rewrite-timestamp=true` utilise `SOURCE_DATE_EPOCH` fourni par `--build-arg` ou l’environnement. `oci-mediatypes=false` sélectionne Docker v2 schema 2 et les listes de manifestes Docker. On peut aussi utiliser `flashbake push --oci-mediatypes=false REGISTRE/IMAGE:TAG`. La conversion d’une image attestée est refusée car elle changerait les empreintes des sujets.

Les annotations acceptent les niveaux `index`, `index-descriptor`, `manifest` et `manifest-descriptor`. Une annotation sans préfixe vise le manifeste. La forme `annotation.CLE=VALEUR` dans `-o` s’applique à cette sortie. Les annotations et attestations utilisent les types de média OCI.

`--sbom` et `--provenance=mode=min|max` produisent des déclarations in-toto non signées. Les formes `--attest type=sbom` et `--attest type=provenance,mode=max` sont équivalentes. L’inventaire SPDX 2.3 contient les fichiers et les paquets détectés dans les bases APK et dpkg. La provenance SLSA v1 inclut l’empreinte du Dockerfile normalisé et les bases résolues. Le mode maximal ajoute notamment les noms des arguments hors proxy, la plateforme du worker et les identifiants des couches. Ces documents accompagnent le manifeste dans l’index. Les sorties `local` et `tar` les placent dans `sbom.spdx.json` et `provenance.json`, par plateforme.

`prune` attend la fin des opérations en cours sur le même stockage. Il supprime les caches d’étapes et de montages, les snapshots, les index de chemins, les téléchargements temporaires et les blobs sans référence. `--all` inclut aussi les bases téléchargées et les images sans tag. Les images nommées et leurs dépendances restent accessibles. Le nombre d’octets affiché concerne les blobs. Chaque worker distant possède son propre cache à nettoyer séparément.

## Analyse et frontends

```sh
flashbake build --check examples/hello
flashbake build --call=targets examples/multistage
flashbake build --call=outline,format=json --target build examples/multistage
flashbake build --progress=rawjson examples/hello 2>progress.jsonl
```

Les requêtes `check`, `targets`, `outline` et `subrequests.describe` n’exécutent aucune étape. Les contrôles natifs couvrent notamment la casse et les noms des étapes, les valeurs par défaut de `FROM`, les continuations vides, les noms d’arguments sensibles, la syntaxe de `ENV` et `EXPOSE` et les sources littérales exclues par `.dockerignore`. `UndefinedVar` vérifie les étapes issues de `scratch` et leurs descendantes. Le contrôle statique ne télécharge aucune base externe pour découvrir ses variables d’environnement.

`# check=skip=JSONArgsRecommended;error=true` rend les avertissements non ignorés bloquants. `# check=experimental=InvalidDefinitionDescription` vérifie aussi les commentaires de description des étapes et arguments. `BUILDKIT_DOCKERFILE_CHECK` permet de remplacer la directive depuis les arguments du build. Ces contrôles statiques ne couvrent pas toutes les règles et résolutions du frontend BuildKit. Le mode `--progress=rawjson` sépare les journaux de sortie standard (`stream=1`) et d’erreur (`stream=2`) de chaque commande.

`# escape=` sélectionne le caractère d’échappement. `# syntax=docker/dockerfile:1` et les variantes 1.x utilisent le parseur natif pour la grammaire reconnue. Pour un frontend local de confiance, `FLASHBAKE_FRONTENDS` désigne un fichier JSON associant un nom exact à un chemin d’exécutable absolu.

```json
{"exemple.local/dockerfile:v2": "/opt/flashbake/frontends/exemple"}
```

L’exécutable reçoit le Dockerfile sur stdin et renvoie un Dockerfile standard sur stdout. Il s’exécute sur le contrôleur dans un répertoire temporaire, avec un environnement limité. Un Dockerfile ne peut choisir que les entrées configurées. Les frontends d’image qui nécessitent le protocole de passerelle BuildKit restent du ressort du [moteur de compatibilité](guide.fr.md#moteur-de-compatibilité-optionnel).
