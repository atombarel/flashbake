# Conception : mode pod

Statut : M0 à M2 et optimisations M3 disponibles. La validation locale kind avec la politique baseline suffit pour cette étape. Les sections suivantes décrivent aussi les jalons futurs. Cible : GitLab Runner (exécuteur Kubernetes) et tout pod Linux non privilégié.

[Accueil en français](../README.fr.md) · [Protocole Kubernetes](../benchmarks/README.fr.md)

## Version disponible (M0–M3)

**Réserver ce mode aux jobs de confiance dans un conteneur jetable. Le premier RUN non caché efface la racine du conteneur.** Les commandes peuvent lire les secrets du pod. Les contrôles de cache et de publication du §3 restent en partie prévus pour M4. Utiliser un store neuf par job.

- Linux amd64 ou arm64, une plateforme native par invocation. Le planificateur garde la racine pour une étape du premier au dernier `RUN`. Les autres étapes peuvent résoudre leurs entrées et effectuer les copies indépendantes. Les étapes sans `RUN` et les builds entièrement en cache ne matérialisent pas la racine.
- Une transition conserve le préfixe commun. Le catalogue des couches abandonnées désigne les sous-arbres à retirer et à restaurer. Au-delà de la moitié du catalogue commun, Flashbake réextrait tout. Après une transition par delta ou une extraction séquentielle, un scan établit la référence. Chaque commande effectue ensuite un scan. Les répertoires sont listés et leurs métadonnées lues en parallèle sur tous les cœurs, les très grands répertoires par blocs de 1 024 entrées. Les entrées sont ensuite visitées dans l’ordre du parcours séquentiel, qui fixe l’ordre du tar et le chemin conservé pour chaque lien physique. L’effacement de la racine supprime les sous-arbres non protégés sur le même pool.
- Les liens physiques de la racine restent partagés pendant un `RUN`. Écrire par un nom modifie donc tous les noms, alors qu’OverlayFS ne copie que le nom écrit. Flashbake affiche un avertissement dans ce cas. Séparer les liens avant chaque `RUN` changerait ce que voit la commande : nombre de liens, `cp -a`, `tar`.
- Les substituts du §9 sont disponibles. Les cibles sont restaurées avant le diff, y compris si la commande échoue. Les copies de bind sont jetables et restent modifiables même avec `ro`. Les secrets ont le mode 0400 par défaut. Le cache en lecture seule est refusé. La taille de tmpfs est ignorée, avec un avertissement. Placer les sockets SSH et fichiers fournis par le job sous un montage ou sous `/flashbake`. L’image minimale permet de relayer un agent existant, mais ne contient pas les outils OpenSSH de chargement des clés privées.
- Le superviseur de chaque commande devient subreaper. Sous `--network=none`, un filtre seccomp laisse les sockets Unix, la lecture des interfaces (`NETLINK_ROUTE`) et le loopback, comme l’espace de noms vide de BuildKit. Les autres destinations reçoivent `ENETUNREACH`. Ce filtre garde le build hermétique. Ce n’est pas une frontière de sécurité. Les scripts heredoc nécessitant une injection, les limites par commande (y compris `--ulimit`), `--add-host`, les options de sécurité et les périphériques sont refusés. Les écritures sous les exclusions font l’objet d’un avertissement général au démarrage, sans surveillance individuelle des fichiers.
- Pour les `RUN` consécutifs (groupes de 16 maximum, hors `rawjson`), une couche à compresser d’au moins 256 Kio est figée dans un tar temporaire. Son diff ID permet de consulter le cache suivant pendant la compression. Une seule couche peut être en attente. Le dernier commit reste synchrone. La publication intervient après le build.
- Les téléchargements restent parallèles. Avec `--no-cache`, ou sans aucun enregistrement de cache importé ou local, chaque base éligible d’une étape avec `RUN` (une couche d’au moins 16 Mio) est indexée pendant son téléchargement : le décodeur lit les octets à mesure qu’ils arrivent. Sinon, la préparation démarre au premier `RUN` non caché : un build entièrement en cache ne décompresse pas la base. L’index décode chaque couche une fois, vérifie son diff ID et ne modifie aucun fichier de l’image dans `/`. La fermeture du plan annule les lectures restantes et attend les travailleurs.
- Pendant ce même décodage, les fichiers ordinaires sont écrits dans une zone d’attente `/flashbake/.stage-*`, sur le système de fichiers de la racine, avec leurs propriétaire, mode, date et attributs définitifs. La première base qui prend la racine en profite dès le téléchargement ; les suivantes la remplissent juste avant leur installation. La zone est limitée au quart de la place libre. Une couche qui n’y tient pas, ou dont le digest ou le diff ID est faux, n’y laisse aucun fichier. Toutes les zones sont supprimées avant le démarrage de chaque commande : un `RUN` tel que `find / -exec chmod` ne peut donc pas altérer un fichier installé plus tard.
- Aucun tar décompressé n’est écrit dans le store. Le store est souvent un volume réseau distinct de la racine overlay : un tar intermédiaire coûtait une écriture et une relecture complètes de chaque couche, et gardait les deux copies dans le cache de pages du job. Un tar `v2/work/pod-*` laissé par une version antérieure est encore relu si son SHA-256 correspond au diff ID, sur le descripteur vérifié. Sinon il est supprimé. `flashbake prune` efface aussi ces fichiers. Aucun lien physique ne relie le store à la racine.
- Au premier échec du cache, sous le verrou de la racine, le chemin rapide applique les whiteouts et les répertoires opaques aux couches inférieures, puis installe uniquement la dernière version de chaque chemin. Les répertoires et liens symboliques sont créés d’abord. Les fichiers gagnants en attente sont ensuite déplacés par `rename`, en parallèle, sans relire le blob. Une couche sans zone d’attente est redécodée en flux et seuls ses fichiers gagnants sont écrits dans `/`. Le décodage s’arrête après le dernier fichier utile. Les petits fichiers passent à un pool d’écriture, borné en mémoire. Les pages du blob sont libérées après la pose. Les liens physiques internes sont créés ensuite. Les empreintes incluent les parents implicites et les ancêtres des montages. La capture des métadonnées pendant la pose évite de reparcourir l’image. Pour les sources de liens remplacées, les ACL POSIX, les périphériques ou les archives ambiguës, l’extracteur ordonné reste disponible. Le contrôle de place utilise notamment ISIZE pour gzip.
- [Archives M3, antérieures au catalogue de COPY](../benchmarks/pod-mode/README.md).
- Activer `FLASHBAKE_TIMINGS=1` pour afficher les durées d’extraction initiale, de scan et de création de chaque couche.

## 1. Problème

Un pod Kubernetes par défaut n’est pas privilégié. Il applique le profil seccomp `RuntimeDefault` et ne donne pas `CAP_SYS_ADMIN`. Dans ce pod :

- `unshare` échoue, donc pas d’espace de noms utilisateur ni de montage ;
- `mount` échoue, donc pas d’OverlayFS ni de nouveau `/proc` ;
- `/proc` et `/sys` sont partiellement masqués.

Le chemin `crun` actuel ([runtime.rs](../src/runtime.rs), fonction `start`) lance `unshare --mount`. Il ne peut donc exécuter aucun `RUN` dans ce pod. Remplacer `crun` par `runc` ne change rien. BuildKit rootless rencontre la même limite.

Les équipes contournent aujourd’hui avec un runner `privileged: true` (DinD) ou un socket Docker monté. Ces deux solutions donnent l’accès au nœud.

## 2. Idée

Dans l’intégration continue, **le pod est déjà le bac à sable**. GitLab crée un pod éphémère par job, puis le détruit. Le mode pod n’ajoute pas de conteneur dans ce conteneur. Il exécute chaque `RUN` **directement sur la racine `/` du pod** :

1. Flashbake efface la racine du pod, sauf ses propres fichiers et les montages.
2. Il y extrait le système de fichiers de l’étape.
3. Il lance la commande `RUN` comme un processus enfant ordinaire.
4. Il repère les fichiers modifiés et les écrit dans une couche OCI.

Kaniko a validé ce modèle. Son abandon par Google en 2025 venait du manque de mainteneurs, pas du modèle. Le mode pod reprend le modèle et corrige les deux faiblesses connues de Kaniko : la lenteur du scan et l’absence de parallélisme.

### Pourquoi pas `chroot`

`CAP_SYS_CHROOT` est accordé par défaut. Mais dans un `chroot`, `/proc` n’existe pas, et il faut `mount` pour l’ajouter. Java, Node, Go (`os.Executable`), `ps` et de nombreux scripts `postinst` lisent `/proc`. L’exécution en place garde le vrai `/proc`, le vrai `/dev` et le vrai `/sys` du pod. C’est le meilleur choix pour la fidélité.

## 3. Modèle de sécurité

Le mode pod donne à un `RUN` **les mêmes pouvoirs que le `script:` du job GitLab**. Ce script exécute déjà n’importe quel code dans le même pod, avec le même jeton et les mêmes variables.

| Configuration | Ce qu’un `RUN` malveillant peut atteindre |
|---|---|
| Runner privilégié ou DinD | Le nœud, puis les autres pods du nœud |
| Socket Docker monté | Le nœud |
| **Mode pod** | Le pod du job : jeton, variables, identifiants du registre |
| `crun` avec `hostUsers: false` | Le bac à sable du `RUN` |

Le mode pod est donc nettement plus sûr qu’un runner privilégié. Il est moins sûr que Docker ou BuildKit, qui isolent chaque `RUN`.

**Hors périmètre.** Le mode pod refuse les Dockerfiles non fiables : merge requests de forks, plateformes de build multi-locataires. Pour ces cas, la réponse est `crun` avec les espaces de noms utilisateur Kubernetes (`hostUsers: false` et `CAP_SYS_ADMIN`, limité au pod).

### Mesures de protection

| Risque | Mesure |
|---|---|
| Effacer la racine d’une machine de développement | Activation uniquement avec le marqueur `/flashbake/.pod-root` présent dans l’image CI officielle (voir §5). Sinon, il faut `FLASHBAKE_RUNTIME=pod` **et** `FLASHBAKE_POD_EPHEMERAL=1`. Refus si le PID 1 est `systemd` ou `init`, ou si `/` n’est pas un montage de conteneur (`overlay`, d’après `/proc/self/mountinfo`). |
| Un `RUN` lit les identifiants du registre | Environnement vidé (`env_clear`, déjà fait par `linux::environment`). Identifiants lus seulement au moment du push, jamais écrits sous `/`. Limite documentée : les variables du job restent lisibles dans `/proc/<pid>/environ` du shell GitLab. |
| Un `RUN` modifie le store ou les couches produites | Store sous `/flashbake`, exclu du diff. Digest vérifié à la lecture de chaque blob avant le push. Store local considéré comme jetable : pas de réutilisation de clichés entre jobs en mode pod, sauf s’ils sont vérifiés. |
| Empoisonnement d’un cache distant partagé | Clés de cache distinctes (`run-pod-v1`). Écriture vers le cache distant (`--cache-to`) refusée par défaut, autorisée par `FLASHBAKE_POD_CACHE_WRITE=1`, à réserver aux branches protégées. |
| Démons laissés par un `RUN` (`service x start`) | Flashbake devient `PR_SET_CHILD_SUBREAPER`. Après la fin du `RUN`, il tue tous ses descendants (`SIGTERM`, puis `SIGKILL`). Les processus détachés lui sont rattachés, il les retrouve donc. |
| `--network=none` | Filtre seccomp : sockets Unix, `NETLINK_ROUTE` et IP sans `SOCK_RAW`. `connect`, `sendto`, `sendmsg` et `sendmmsg` passent par une notification utilisateur seccomp qui n’autorise que le loopback, sinon `ENETUNREACH`. `io_uring` est refusé. Sans `CAP_SYS_ADMIN`, le filtre impose `no_new_privs`, donc on ne l’applique qu’à ces `RUN`. |

## 4. Choix automatique du moteur

`FLASHBAKE_RUNTIME=auto` devient la valeur par défaut. Flashbake teste les moteurs dans cet ordre :

1. **`crun`** si un `unshare --user --mount` de test réussit. C’est le cas des postes de développement, des runners privilégiés et des pods avec `hostUsers: false`.
2. **`pod`** si l’UID effectif est 0, si Flashbake tourne dans un conteneur et si les garde-fous du §3 passent.
3. Sinon, **échec explicite** avec la marche à suivre : activer `hostUsers: false`, ou lancer le job en root avec l’image Flashbake.

`FLASHBAKE_RUNTIME=crun|pod` force un moteur. Le moteur choisi est affiché au début du build.

## 5. Image CI

Le mode pod efface `/`. Tout ce dont le job a besoin après l’effacement vit donc sous `/flashbake`, que Flashbake n’efface jamais.

```
/flashbake/bin/flashbake      binaire statique (musl)
/flashbake/bin/sh, ...        mksh et commandes Toybox statiques pour les jobs CI
/flashbake/licenses/          notices de mksh, Toybox et musl
/flashbake/certs/ca.pem       certificats racine
/flashbake/store/             store, sauf si FLASHBAKE_CACHE pointe vers un volume
/flashbake/.pod-root          marqueur d’activation
```

Le [Dockerfile pod](../ci/Dockerfile.pod) est distinct de l’image historique. Depuis un environnement Linux natif avec Rust, CMake, musl-tools et Docker, construire et tester ainsi :

```sh
target="$(uname -m)-unknown-linux-musl"
rustup target add "$target"
env "CC_$(echo "$target" | tr - _)=musl-gcc" cargo build --locked --release --target "$target"
mkdir -p target/pod-image
cp "target/$target/release/flashbake" target/pod-image/
ci/build-pod.sh flashbake:pod target/ci.tar
docker load -i target/ci.tar
python3 scripts/test-pod.py flashbake:pod
```

Le test utilise Docker uniquement pour créer les conteneurs jetables, sans leur donner le socket. Il vérifie le refus sans marqueur, les UID/GID et modes du tar OCI, la suppression d’un fichier, la survie du shell et le nettoyage des processus détachés.

L’image est `FROM scratch`. `PATH=/flashbake/bin`. `SSL_CERT_FILE=/flashbake/certs/ca.pem`. Le lien `/bin/sh` est disponible au démarrage. Après le remplacement de la racine, utilisez `sh` via le `PATH` ou `/flashbake/bin/sh`. La [liste des commandes disponibles](ci-image.md) est limitée.

```yaml
build:
  image: registry.example/flashbake:latest
  script:
    - flashbake build -t "$CI_REGISTRY_IMAGE:$CI_COMMIT_SHA" --push .
```

Après le build, `/` contient le système de fichiers de la dernière étape. Le job peut continuer avec les outils de `/flashbake/bin`.

## 6. Chemins exclus

Flashbake n’efface jamais ces chemins, ne les extrait pas et ne les inclut pas dans le diff :

- tout point de montage listé dans `/proc/self/mountinfo` sauf `/` : `/proc`, `/sys`, `/dev`, `/etc/hosts`, `/etc/resolv.conf`, `/etc/hostname`, `/var/run/secrets/...`, le répertoire du dépôt (`/builds/...`), les scripts GitLab, les volumes ;
- `/flashbake` ;
- le contexte de build, s’il n’est pas déjà sous un montage.

Si une couche de l’image de base contient un fichier sous un chemin exclu, Flashbake l’ignore et affiche un avertissement. C’est le cas de `/etc/hosts`, comme dans Docker. Si un `RUN` écrit sous un chemin exclu, l’écriture n’apparaît pas dans l’image, et Flashbake affiche un avertissement. Il faut documenter un cas fréquent : un `emptyDir` monté sur `/tmp` par le pod rend `/tmp` invisible dans l’image.

Pour l’utilisateur, `/etc/hosts` et `/etc/resolv.conf` sont ceux du pod. Le comportement correspond à celui de Docker, qui monte aussi ces fichiers. Le nom d’hôte reste celui du pod, car il n’y a pas d’espace de noms UTS. C’est un écart mineur avec `buildkitsandbox`.

## 7. Exécution d’un `RUN`

Le parcours, les empreintes et le calcul du diff sont définis dans [snapshot.rs](../src/runtime/snapshot.rs). En root, `chown` fonctionne vraiment (`CAP_CHOWN` est accordé par défaut).

```
rootfs::switch(étape)            // §8 : ramène / à l'état de l'image parente
monter les --mount (§9)
fork
  enfant : setgroups/setgid/setuid(USER), chdir(WORKDIR), setrlimit, exec
  parent : subreaper, journaux via linux::logged
tuer les descendants restants
démonter les --mount
diff : scan parallèle (§10.2), comparé à l'état connu
linux::commit -> couche OCI   // existant
mettre à jour l'état connu de / avec le résultat du scan
```

Capacités par défaut d’un conteneur qui suffisent : `CHOWN`, `DAC_OVERRIDE`, `FOWNER`, `FSETID`, `SETUID`, `SETGID`, `SETFCAP` (xattrs `security.capability`, par exemple `ping`), `MKNOD`, `KILL`.

Architecture étrangère : le mode pod l’accepte si le nœud a enregistré `qemu-user` dans `binfmt_misc` avec le drapeau `F`. Sinon, il refuse avec un message clair. Il n’a pas d’émulateur à monter.

## 8. Changement d’étape

Il n’y a qu’une racine par pod. Flashbake garde en mémoire **l’état connu de `/`** : pour chaque chemin, le `Stamp` (inode, mode, taille, `mtime`, `ctime`) et la couche d’origine.

Pour passer de l’état actuel à l’image `I` :

1. Trouver le plus long préfixe commun entre les couches de l’état actuel et celles de `I`.
2. Si les couches diffèrent après ce préfixe, annuler celles de trop avec le catalogue (`rootfs::Catalog`). Cela revient à supprimer leurs fichiers et à restaurer les versions masquées depuis les couches inférieures. Si l’annulation touche plus de la moitié des fichiers, il est plus rapide de tout effacer et de réextraire.
3. Appliquer les couches restantes de `I` dans l’ordre, en gérant les whiteouts et les répertoires opaques (`rootfs::extract`, mode `Seed`).

Cas fréquent : étapes successives d’un même Dockerfile. Le préfixe couvre tout. Seuls les nouveaux `RUN` et `COPY` sont appliqués, donc aucun coût de changement.

Cas d’un succès de cache suivi d’un échec : les couches trouvées dans le cache sont appliquées par delta, sans réextraction de la base.

## 9. Montages `RUN --mount`

Sans `mount(2)`, chaque type de montage a son substitut :

| Type | Substitut | Remarque |
|---|---|---|
| `cache` | `rename(2)` du répertoire de cache vers la cible, puis retour après le `RUN` | Même système de fichiers requis. Si le cache est sur un autre périphérique (volume), il est copié une fois par build sous `/flashbake`, sur le périphérique de la racine, puis recopié dans le cache à la fin du build. Un lien symbolique reste le dernier recours. |
| `secret` | Fichier écrit en `0400` à la cible, supprimé après le `RUN` | Limite documentée : le `RUN` peut le copier ailleurs. C’est vrai dans Docker aussi. |
| `bind,from=<étape>` | Copie de l’arbre de l’étape (via `copy_file_range`) dans un répertoire temporaire, puis `rename` vers la cible | L’arbre vient des couches du store, pas d’une seconde racine. |
| `ssh` | Socket relayé à la cible (`mounts::linux::bridge` existe) | — |
| `tmpfs` | Répertoire vide, vidé après le `RUN` | Pas de vrai tmpfs. `size=` est ignoré avec un avertissement. |

Les cibles de montage sont exclues du diff pendant le `RUN`.

## 10. Vitesse

L’objectif est le build OCI le plus rapide en CI Linux non privilégiée. La référence à battre est BuildKit sur DinD et Kaniko.

### 10.1 Pas de double scan

Le mode pod fait un seul parcours par `RUN` : l’état « avant » est l’état connu, produit par l’extraction ou par le scan du `RUN` précédent.

### 10.2 Scan parallèle sans hachage

Kaniko est lent parce qu’il parcourt l’arbre sur un seul fil et hache le contenu des fichiers. Le mode pod :

- parcourt l’arbre avec un pool de fils (`parallel::try_for_each`), avec `getdents64` et `statx` ;
- compare le `Stamp` sans lire le contenu. `ctime` ne peut pas être forgé par un processus, `utimensat` le met à jour ;
- vise moins de 150 ms pour 60 000 fichiers avec le cache disque chaud (Debian avec Node). Ce chiffre est à mesurer en M1.

Piste v2, seulement si le profilage montre que le scan domine : `inotify` sur tous les répertoires pour ne revisiter que les répertoires touchés. `fanotify` demande `CAP_SYS_ADMIN`. `inotify` ne voit pas les écritures par `mmap` sur un fichier existant (base rpm Berkeley DB), donc il faudrait un scan complet de contrôle. On ne le fait pas en v1.

### 10.3 Compression en arrière-plan

Dès que le scan d’un `RUN` est fini, Flashbake écrit la liste des fichiers modifiés dans un tar non compressé, ce qui revient à lire les fichiers. Le `RUN` suivant démarre ensuite. La compression, le digest et le push du tar tournent en parallèle de l’exécution suivante. Le tar non compressé est indispensable : le `RUN` suivant peut réécrire les fichiers.

### 10.4 Ordonnancement des étapes

L’ordonnanceur actuel ([frontend.rs](../src/frontend.rs), `std::thread::scope`) lance les étapes indépendantes en parallèle. En mode pod, **les `RUN` sont sérialisés** par un verrou sur la racine. Le reste continue en parallèle : pulls, `COPY`, `COPY --from`, compression, push. L’ordre des étapes est choisi pour réduire les changements de racine (§8) : on enchaîne les `RUN` d’une même étape, et une étape sans `RUN` ne demande jamais la racine.

C’est la seule perte face à BuildKit sur les Dockerfiles avec plusieurs étapes `RUN` indépendantes et lourdes. À mesurer. Si la perte est importante, la réponse est `crun` avec `hostUsers: false`, pas une seconde racine.

### 10.5 Extraction

- Premier build sur pod vide — Flashbake télécharge les blobs en parallèle. Une base éligible est décompressée, indexée et mise en attente sous `/flashbake` pendant son téléchargement, sans toucher au reste de la racine. L’installation attend un défaut de cache et la vérification de toutes les couches. Ce choix évite de devoir annuler une destruction partielle du système de fichiers du job.
- Si le store contient des tars décompressés, le plan relit et vérifie leur diff ID, puis copie les plages utiles en parallèle. Les clichés OverlayFS de crun peuvent contenir des marqueurs privés et des UID remappés. Le mode pod ne les réutilise pas. Il ne fait pas de lien physique vers le store et ne demande pas explicitement de reflink. Les offsets des fichiers dans un tar ne sont pas forcément alignés pour un clonage de plages.
- Stockage éphémère : la racine extraite compte dans la limite `ephemeral-storage` du pod. Flashbake estime la taille avant l’extraction et échoue tôt si elle dépasse la place libre.

## 11. Écarts avec Docker, à documenter

- Pas de limites CPU ou mémoire par `RUN`. Les limites du pod s’appliquent. `--memory`, `--cpus` et `--device` sont refusés.
- Le nom d’hôte est celui du pod.
- `--security=insecure` n’a pas de sens et est refusé.
- `--network=host` est accepté, c’est le comportement réel. `--network=none` passe par le filtre seccomp.
- Les `RUN` de plusieurs étapes ne s’exécutent pas en même temps.

## 12. Plan

| Jalon | Contenu | Critère de sortie |
|---|---|---|
| M0 | `FLASHBAKE_RUNTIME=auto`, test `unshare`, détection du conteneur, garde-fous, image CI `FROM scratch` | Refus vérifié sur un poste et dans un conteneur sans marqueur |
| M1 | `runtime/snapshot.rs` partagé, `runtime/pod.rs` pour une étape, exclusions via `mountinfo`, subreaper | Les six Dockerfiles d’exemple, avec leurs vrais `RUN`, construits dans un pod `kind` avec Pod Security « baseline » |
| M2 | Changement d’étape par delta, montages (§9), application des couches en cache | Multi-étapes Go → distroless. `chown` vérifié dans les UID/GID de l’archive OCI, sur Node, nginx et Redis |
| M3 | Scan parallèle, compression en arrière-plan, ordonnancement | Benchmarks complets contre Kaniko (fork Chainguard), BuildKit rootless et DinD, à froid et en incrémental |
| M4 | Durcissement (§3), job GitLab de bout en bout avec l’exécuteur Kubernetes, documentation | Job GitLab vert sans `privileged: true` |

## 13. Questions ouvertes

1. **Workers distants** (`FLASHBAKE_WORKER`) : à retirer ? Le besoin n’est plus prioritaire.
2. **Persistance du store entre jobs** : un volume partagé accélère beaucoup, mais il ouvre l’empoisonnement entre jobs (§3). Faut-il une vérification complète des clichés au chargement, ou n’autoriser que le cache distant adressé par contenu ?
