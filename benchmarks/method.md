# Mesurer un build avec la base seule en cache

[Tableaux p50 et p95](README.md) · [Mémoire et extraction](memory.md) · [Graphique](report.html) · [Programme de mesure](../scripts/bench-linux.py) · [Vérificateur](../scripts/report.py)

## Question et périmètre

Pour chaque moteur, combien de temps s’écoule entre le lancement de la commande et la disponibilité de sa sortie, si la base est déjà là et qu’aucune étape n’a de résultat réutilisable ?

Le chronomètre monotone Python encadre le lancement et l’attente du processus complet. Le coût inclut le client, le calcul du build, la compression, les écritures et l’export demandé. La génération du contexte, le téléchargement initial, la préparation du cache et la vérification des résultats sont exclus. Un `docker image save` utilisé pour contrôler une image déjà chargée est hors chronomètre. Aucun `docker run` ni push réseau n’entre dans les mesures.

Le test tourne en séquence dans un LXC Debian 13 non privilégié sur Proxmox, avec quatre vCPU AMD Ryzen 7 5800X et 4 Gio de mémoire. Les deux moteurs utilisent le même stockage local et les mêmes contextes Linux x86-64. Le cache de pages du noyau reste actif. Les temps ne décrivent donc pas une machine démarrant à froid.

Le compte `tester` utilise l’UID 1000, sans appartenance au groupe Docker. Pour le mappage des propriétaires des couches dans ce LXC imbriqué, ses plages d’identifiants subordonnés commencent à 10 000 et contiennent 50 000 entrées. Ce choix tient compte de la plage de l’espace utilisateur parent. Adapter les plages au runner et aux propriétaires réellement présents dans les bases.

Le comparatif comprend neuf cas, trois modes, deux états du cache, deux moteurs et vingt répétitions, soit 2 160 builds. [L’expérience mémoire](memory.md) ajoute 400 builds avec le même exécutable. Les [mesures de la première version Linux](baseline/README.md) et les [essais initiaux sur Mac](legacy/README.md) restent séparés.

## Trois sorties comparables

| Série | État initial du premier build | Fin du chronomètre |
| --- | --- | --- |
| `oci` | Base dans chaque moteur, Flashbake UID 1000 sans accès au socket Docker, client Docker sous root dans le LXC | Archive OCI complète écrite sur disque avec compression gzip |
| `load` | Base dans chaque moteur, les deux clients sous root dans le LXC | Image chargée et taguée dans le moteur Docker privé |
| `docker-base` | Base dans Docker seulement, répertoire Flashbake vide, les deux clients sous root dans le LXC | Image chargée et taguée dans Docker, récupération de la base incluse |

Les deux dernières séries utilisent exactement `docker build` comme nom de commande. Pour Flashbake, l’exécutable nommé `docker` est un lien vers le binaire Rust. Le moteur privé est nécessaire à la comparaison et au chargement du résultat. Le solveur Rust n’appelle aucun build Docker. La première série fonctionne sans accès à ce moteur.

En mode `load`, le client Flashbake vérifie si le stockage Docker contient la base attendue. Il peut lui transmettre uniquement les nouveaux blobs avec un manifeste complet. En mode `docker-base`, Flashbake doit d’abord acquérir les blobs par le socket Docker. Pour les étapes contenant un `RUN`, cette lecture peut se faire en parallèle de l’extraction en mémoire. Le temps de chaque client est mesuré de bout en bout, quelle que soit sa stratégie.

La commande passe `--network=none --provenance=false --progress=plain` et un tag. Le mode `oci` ajoute `-o type=oci,dest=…,compression=gzip`. Flashbake encode les nouvelles couches gzip avec `Compression::fast()`. Docker utilise son réglage gzip par défaut. Les octets de l’archive, l’historique et les identifiants peuvent donc varier. Les sorties fonctionnelles doivent correspondre.

## Comment le cache est contrôlé

1. Un `containerd` et un `dockerd` privés sont lancés sur des sockets Unix temporaires, avec leurs propres répertoires de données et de configuration. Le programme contrôle le chemin du stockage Docker et l’absence initiale d’images. Il refuse de purger un moteur différent. Chaque série possède une seule base, soit `alpine:3.22`, soit `node:24-alpine`.
2. Docker reçoit un `pull --platform=linux/amd64`. Avant chaque build de la série « base seule », le programme retire les tags de sortie éventuels, purge uniquement le builder dédié et vérifie que `docker buildx du` est vide et que la seule image visible est la base. Docker peut conserver le système de fichiers de la base décompressé par son pull. Les traces ne doivent mentionner aucun `CACHED` d’étape applicative. Le test ne force pas l’effacement physique de tous les blocs que containerd pourrait encore détenir sans référence.
3. Flashbake reçoit un `pull` dans un répertoire de préparation. Pour chaque mesure « base seule », le programme crée un nouveau répertoire contenant exclusivement la référence de cette base, sa configuration et ses blobs compressés. Des assertions vérifient les noms et la liste exacte des blobs. Aucun index de chemins, snapshot décompressé, montage persistant, résultat d’étape ou tag de sortie ne précède le build. En mode `docker-base`, le répertoire est totalement vide. Le jeu de préparation sert alors uniquement à vérifier les digests.
4. `FLASHBAKE_ENGINE=native` et `FLASHBAKE_OFFLINE=1` empêchent tout recours au moteur de compatibilité ou au registre pendant les mesures Flashbake. Chaque trace « base seule » doit contenir au moins une étape calculée et aucune réutilisation. Un simple `--no-cache` ne donnerait pas cet état initial.
5. Les deux moteurs alternent le premier passage pour chaque paire. Les séries « à chaud » réutilisent le Dockerfile, le contexte et les résultats du dernier build. En mode Docker, une paire d’amorçage supplémentaire non mesurée rétablit les deux tags après les remises à zéro. Les traces à chaud doivent contenir des réutilisations pour les deux moteurs, sans nouvelle étape Flashbake.

## Dockerfiles et données

| Cas | Travail demandé |
| --- | --- |
| `link` | `COPY --link` de 8 octets vers `/message`. La couche peut être construite sans résoudre la destination dans la base. |
| `copy` | Même entrée avec `COPY` ordinaire. Flashbake examine les chemins, les répertoires et les liens de la base. |
| `mib` | `COPY` d’un fichier pseudo-aléatoire déterministe de 1 Mio. |
| `tree` | Copie de 256 fichiers de 1 Kio et exclusion d’un fichier `.env` supplémentaire. |
| `run` | `RUN echo hello > /message`. Inclut la préparation du système de fichiers, la création du conteneur et la couche de résultat. |
| `multi` | [Deux étapes Alpine](../examples/multistage/Dockerfile) avec deux `RUN`, `WORKDIR`, suppression, `COPY --from`, changement de propriétaire et de droits, et contrôle de santé. |
| `thirty` | Dix répétitions de `ENV`, `COPY` et `RUN` entre `FROM` et `CMD`. |
| `node` | [Node 24 Alpine](../examples/node/Dockerfile), contrôle syntaxique d’un fichier JavaScript, changement de propriétaire et second `RUN` sous l’utilisateur `node`. Aucun téléchargement npm. |
| `npm` | [Application Node en trois étapes](../examples/npm/Dockerfile). Un `npm ci --offline` installe une dépendance locale avec un cache monté. `npm run build` produit `dist`. La dernière étape récupère uniquement ce répertoire avec `COPY --from` et change d’utilisateur. |

Le cas npm définit `CI=true` et `NPM_CONFIG_UPDATE_NOTIFIER=false` dans le même Dockerfile pour les deux moteurs. Il inclut le lancement de npm et du script Node, sans téléchargement de paquets. Une compilation importante ou une installation en ligne introduirait ses propres coûts.

## Contrôles et statistiques

Pour chaque sortie, le vérificateur contrôle la plateforme, les tailles et SHA-256 des descripteurs du manifeste, de la configuration et de chaque couche, puis les `diff_ids` après décompression. Les couches de base doivent correspondre aux mêmes digests dans les deux moteurs. La configuration d’exécution et les fichiers ordinaires ajoutés sont comparés par chemin, SHA-256 du contenu, mode, UID et GID. Le fichier exclu doit être absent. Cette comparaison ne prouve pas l’équivalence de tous les attributs de tous les systèmes de fichiers.

Les JSON contiennent les arguments, le Dockerfile, les versions, les empreintes des bases et du binaire, les valeurs individuelles en millisecondes, les tailles des sorties, les comptes de cache et la première trace de chaque série. La médiane de 20 valeurs est la moyenne des 10ᵉ et 11ᵉ valeurs triées. Le p95 utilise le rang entier supérieur, donc la 19ᵉ valeur. Aucun extrême n’est supprimé. Les observations mesurent ces machines et ces entrées, sans garantie statistique sur une autre charge.

Le test complémentaire `scripts/bench-memory.py` compare l’extraction sur disque, un tmpfs de 64 Mio, le budget automatique puis la base extraite par `pull --unpack`. Il vérifie la présence des seuls index et répertoires extraits correspondant aux digests des couches de la base pour ce dernier réglage. Chaque mesure utilise un cache distinct, sans tag construit, sans résultat de commande et sans montage npm prérempli. Le coût de la préparation hors ligne est chronométré à part. Les quatre réglages changent d’ordre à chaque répétition. Les archives produites par Flashbake doivent être identiques octet pour octet au sein de chaque scénario.

Pour les pics de mémoire, le programme tourne dans un service systemd temporaire avec délégation du contrôleur mémoire. Avant de démarrer le chronomètre, le lanceur entre dans un nouveau cgroup v2 réservé à l’essai. Flashbake et ses descendants en héritent. Après l’arrêt du chronomètre, le lanceur retourne dans son groupe initial, vérifie que le groupe de test est vide, lit [`memory.peak`](https://docs.kernel.org/admin-guide/cgroup-v2.html#memory) et retire le groupe. La préparation, la lecture de l’archive de sortie par le vérificateur et les pages déjà imputées à d’autres groupes sont exclues. Les nouvelles allocations du lanceur pendant l’exécution sont incluses. Cette mesure distingue le pic du groupe de la place occupée par les couches dans le tmpfs.

## Reproduire sur une machine jetable

Utiliser Python 3.11 ou plus récent, une installation Docker avec le magasin d’images containerd, Buildx, `crun`, `uidmap`, `unshare` et un compte ordinaire sans accès au socket Docker. Le pilote de comparaison démarre des démons locaux dédiés en tant que root. Vérifier que le compte ordinaire peut lire le dépôt et exécuter le binaire. Les sorties sont écrites dans `target/` et les fichiers publiés dans `benchmarks/` restent intacts.

Depuis la racine des sources livrées, `sha256sum -c benchmarks/inputs.sha256` vérifie les fichiers Rust, le manifeste Cargo, les dépendances verrouillées, les tests, les exemples et les deux programmes de mesure. Leurs empreintes ont été comparées à celles des fichiers du LXC. Chaque JSON indique aussi le SHA-256 du binaire utilisé. L’archive Linux glibc contient ce binaire.

```sh
cargo build --release --locked
for mode in oci load docker-base; do
  sudo python3 scripts/bench-linux.py --user tester --runs 20 --mode "$mode"
  sudo python3 scripts/bench-linux.py --user tester --runs 20 --mode "$mode" --cases node npm
done
sudo systemd-run --quiet --collect --wait --pipe --working-directory="$PWD" \
  -p Delegate=memory -p DelegateSubgroup=rv-driver \
  /usr/bin/python3 scripts/bench-memory.py --user tester --runs 20 --cgroup-peaks
python3 scripts/report.py --source target --out target/new-report
```

Sans délégation systemd, `sudo python3 scripts/bench-memory.py --user tester --runs 20` fournit les temps et l’utilisation du tmpfs sans les pics. Pour une vérification courte, ajouter par exemple `--runs 2 --cases copy run` à une seule invocation de `bench-linux.py`. Le rapport consolidé demande les six séries complètes. On peut recalculer le rapport fourni sans Docker ni nouvelle mesure.

```sh
python3 scripts/report.py
```
