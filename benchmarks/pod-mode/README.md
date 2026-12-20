> Série historique · [Protocole actuel](../README.fr.md)

# Flashbake en pod Linux — mesures M3

## Durée du processus de build et coût du banc de test

[Mesures par build et essais Go](lifecycle.json) · [Script](../../scripts/bench-pod.py)

**La mesure principale est la durée de vie du processus de build**, de `State.StartedAt` à `State.FinishedAt` dans Docker. Le même calcul s’applique aux quatre moteurs. Docker sert uniquement de banc de test pour simuler un pod Linux avec les capacités par défaut et pour exécuter les concurrents. **Flashbake ne dépend pas de Docker** et ne reçoit aucun socket Docker. Le délai de nettoyage de Docker dans le LXC ne fait pas partie du temps de build d’un job GitLab.

Un conteneur neuf exécute directement `flashbake build`, l’exécuteur Kaniko, `docker buildx build` ou `buildctl build`. Pour les deux derniers, la commande attend le travail du démon puis écrit l’archive. Le démon est lancé à part, avec un socket Unix privé. Sa mise en route et son arrêt sont mesurés séparément. La durée du processus inclut l’export de l’archive. Les anciennes commandes en `docker exec` sont exclues de la comparaison principale.

Les temps ci-dessous viennent d’une campagne distincte. Docker Hub a répondu HTTP 429 sur les deux hôtes. Un registre HTTP local par architecture a donc reçu les sept bases depuis `mirror.gcr.io/library`. Le script change uniquement leur préfixe dans une copie du contexte. Il conserve les commandes, les montages et les sorties Docker des huit projets. Les résultats du premier rapport plus bas incluent la suppression et les pulls publics. Ils ne constituent pas une référence à soustraire aux nouveaux chiffres.

**Après modification des sources**, les moyennes géométriques de Flashbake baissent de 0,581 à 0,367 s sur amd64 et de 0,650 à 0,475 s sur ARM64 avec un store persistant. Avec un registre seul, elles passent de 1,388 à 1,148 s sur amd64 et de 1,434 à 1,041 s sur ARM64. Les 312 observations principales couvrent huit exemples, trois phases et treize combinaisons de moteur, version, architecture et mode de cache.

Go illustre les limites de ces moyennes. Sur amd64 avec store persistant, le processus passe de 3,118 à 1,558 s, dont 1,053 s de matérialisation contre 2,565 s avant. DinD termine en 0,852 s. Sur ARM64 avec store persistant, Go régresse de 3,122 à 3,619 s, contre 0,625 s pour BuildKit rootless. Avec registre seul, Go passe de 10,517 à 8,811 s sur ARM64, mais de 28,070 à 43,108 s sur amd64. Dans ce dernier essai, la matérialisation tombe de 7,011 à 0,843 s, la commande Go prend 28,923 s et la publication 11,756 s. Kaniko termine en 40,066 s et DinD en 51,450 s.

### Où part le temps sur amd64 ?

Le LXC Debian 13 utilise Docker 26, `overlay2`, extfs, `userxattr=true` et `Native Overlay Diff=false`. Le conteneur Flashbake est root, avec `CapEff=00000000a80425fb`, seccomp 2 et `unshare: Operation not permitted`. L’écart historique de 9,468 s ne peut pas être décomposé rétroactivement. Le nouveau chronométrage de la série initiale reproduit un délai variable **après la fin du processus, pendant que le client attend encore Docker**.

- Go modifié avant optimisation a pris 0,077 s à créer, 11,369 s dans `docker start -a` dont 3,920 s dans Flashbake, puis 0,659 s dans `docker rm -v`.
- Une sonde indépendante a mesuré 4,005 s dans Flashbake, 4,008 s entre `StartedAt` et `FinishedAt`, puis 16,2 s avant le retour de `start -a`. La suppression explicite a pris 1,411 s.
- Sur le nouveau binaire, Go modifié a passé 2,575 s dans le processus, 23,217 s entre sa fin et le retour du client, puis 0,931 s dans la suppression. Les événements Docker donnent 25,786 s de `start` à `die` et 0,944 s de `die` à `destroy`. Des threads dockerd attendaient le journal ext4 (`jbd2_log_wait_commit`) pendant la campagne. Ces observations situent le délai dans la gestion de fin de conteneur. Elles ne prouvent pas qu’une opération précise du pilote explique chaque attente.

### Source modifiée et autres phases

Moyennes géométriques en secondes, une observation par projet et phase. **Froid, identique et modifié** mesurent le processus dans le conteneur. Les trois dernières colonnes isolent, pour une modification, le temps total de la commande attachée (processus inclus), la suppression explicite de ce conteneur et le démarrage du démon si celui-ci est neuf. Ces trois colonnes ne s’ajoutent pas à la durée du processus. Le JSON distingue `process`, `seconds`, `teardown`, `setup` (création), `daemon_setup` et `daemon_rm`. Le temps attaché se décompose en `startup`, `process` et `detach` à l’arrondi près. Le champ `build_ms` mesure la durée interne de Flashbake en millisecondes.

| Hôte | Cache | Moteur | Froid | Identique | Modifié | Attaché | Suppression | Démarrage démon |
|---|---|---|---:|---:|---:|---:|---:|---:|
| amd64 | Persistant | Flashbake avant | 1,107 | 0,029 | 0,581 | 3,106 | 0,115 | — |
| amd64 | Persistant | Flashbake après | 0,834 | 0,032 | 0,367 | 3,246 | 0,122 | — |
| amd64 | Persistant | DinD | 7,360 | 0,654 | 1,284 | 1,648 | 0,026 | — |
| amd64 | Registre | Flashbake avant | 1,417 | 0,602 | 1,388 | 4,256 | 0,131 | — |
| amd64 | Registre | Flashbake après | 1,222 | 0,399 | 1,148 | 6,081 | 0,131 | — |
| amd64 | Registre | DinD | 7,059 | 2,131 | 6,837 | 7,296 | 0,022 | 0,638 |
| amd64 | Registre | Kaniko | 5,408 | 0,399 | 4,493 | 5,052 | 0,076 | — |
| arm64 | Persistant | Flashbake avant | 1,274 | 0,099 | 0,650 | 0,950 | 0,162 | — |
| arm64 | Persistant | Flashbake après | 0,953 | 0,107 | 0,475 | 0,663 | 0,204 | — |
| arm64 | Persistant | BuildKit rootless | 3,117 | 0,385 | 0,798 | 0,941 | 0,060 | — |
| arm64 | Registre | Flashbake avant | 1,376 | 0,739 | 1,434 | 1,699 | 0,218 | — |
| arm64 | Registre | Flashbake après | 1,199 | 0,542 | 1,041 | 1,484 | 0,170 | — |
| arm64 | Registre | BuildKit rootless | 3,172 | 0,939 | 3,110 | 3,274 | 0,075 | 0,380 |

Sur Go amd64, un contrôle isolé après préchauffage a alterné les versions dans l’ordre avant, après, après, avant. Aucune autre campagne ne tournait dans le LXC. Chaque build modifie la source et exporte l’archive. La matérialisation passe de 2,598 et 2,583 s à 1,243 et 0,993 s. Les chronomètres internes passent de 3,264 et 3,392 s à 2,992 et 1,550 s. Le client subit toujours des délais importants, avec 11,704 et 11,343 s avant, puis 24,138 et 10,753 s après. Deux observations par version ne permettent pas de conclure à un gain de bout en bout.

Le mode persistant conserve un volume Flashbake ou un démon par projet. Le mode registre recrée le conteneur et le démon à chaque phase, sans volume de build. Seul le registre transmet le cache. Les imports commencent à la deuxième phase et les exports font partie du chronométrage. Kaniko utilise toujours un conteneur neuf et un cache de registre. Sa ligne unique couvre donc les deux modes. Le cache de compilation Go monté localement ne traverse pas les jobs en mode registre. Les images des moteurs sont préchargées et le service de registre est déjà disponible.

Les observations amd64 subissent une forte pression d’E/S, avec des attentes de plusieurs secondes jusque dans les opérations Docker. Les premières séries se sont chevauchées sur le LXC. Elles figurent dans les données sous `series=initial` et sont exclues du tableau. Pour le registre, le premier essai amd64 de Flashbake après optimisation avait donné 3,002 s de processus et 10,677 s de client attaché en moyenne sur les modifications. Les mesures principales amd64 ont été faites sans campagne concurrente. Des essais ARM64 ont également partagé l’hôte avec la compilation de variantes et des tests. La réutilisation d’un nom d’archive supprimé sous OrbStack a donné des erreurs ENOENT avec buildctl. Les deux séries BuildKit ont été rejouées avec un nom distinct par phase, sans échec. Les mesures illustrent le coût de ce montage de test. Elles ne prédisent ni le nettoyage du pod par GitLab ni un classement universel des moteurs.

### Essais ciblés sur Go ARM64

Trois modifications de commentaire par variante, cache de compilation et volume locaux chauds, même sortie. Les médianes internes sont de 4,320 s avant et 3,011 s après. Le temps de matérialisation passe de 3,225 s à 2,084 s. Dans la série principale, le processus Go ARM64 avec cache persistant prend au contraire 3,122 s avant et 3,619 s après. Le témoin et les variantes présentent une dispersion importante.

Deux séries instrumentées isolent les choix d’implémentation. Ces variantes temporaires ne sont pas des options produit. Les différences ne sont pas additives.

| Variante | Médiane du build (s) | Observation |
|---|---:|---|
| Témoin A | 2,308 | Préparation et copie parallèles, tars vérifiés |
| Vérification des empreintes par un parcours supplémentaire | 2,599 | 96 ms pour le parcours lui-même, aucun faux changement |
| Préparation à la demande en série | 2,723 | La recherche de cache ne masque plus la préparation |
| Décompression et copie en série | 2,676 | Préparation de 501 ms contre 193 ms |
| Décompression forcée des blobs | 4,087 | Préparation de 940 ms contre 193 ms |
| Témoin B | 2,465 | Même stratégie que le témoin A |
| Préparation parallèle différée au défaut de cache | 2,769 | Le travail spéculatif porte sur les tars, sans toucher à la racine |
| Copie avec un seul travailleur | 3,037 | Installation de 1,952 s contre 1,848 s |

### Reproduire les deux modes

Définir `POD_BASE_REGISTRY` avec l’adresse IP et le port d’un registre HTTP de test accessible aux conteneurs, contenant les bases dans `library/`. Sans cette variable, les pulls restent publics et le script crée un registre temporaire pour le cache si nécessaire. Pour comparer une ancienne image, choisir `POD_IMAGE=fb-pod:before`. Les fichiers JSONL contiennent les mesures et les répertoires conservent les journaux.

```sh
python3 scripts/bench-pod.py local flashbake kaniko dind > local.jsonl
POD_SCENARIO=registry python3 scripts/bench-pod.py ci flashbake kaniko dind > ci.jsonl
# Sur ARM64, utiliser flashbake rootless comme liste des moteurs.
```

## Première campagne M3

[Rapport interactif hors ligne](report.html) · [120 mesures et durées internes par RUN](results.json) · [Script](../../scripts/bench-pod.py)

Chaque valeur ci-dessous est la moyenne géométrique des huit temps muraux en secondes. Une seule observation par couple scénario et moteur. Les écarts faibles sont sensibles au réseau, à la charge de la machine et aux caches du registre. Les groupes d’architectures sont indépendants.

| Hôte | Moteur | Froid | Identique | Source modifiée |
|---|---|---:|---:|---:|
| amd64 | Flashbake | 5,398 | 0,367 | 2,692 |
| amd64 | DinD | 7,239 | 1,176 | 1,768 |
| amd64 | Kaniko | 8,086 | 3,162 | 7,363 |
| arm64 | Flashbake | 4,955 | 0,530 | 1,308 |
| arm64 | BuildKit rootless | 6,235 | 0,670 | 1,247 |

Sur amd64, Flashbake arrive en tête à froid dans les huit cas. Après modification, DinD gagne sept fois. Sur Go modifié, les 12,472 s de Flashbake incluent 3,004 s mesurées dans le processus, dont 2,526 s d’extraction et de scan initial et 0,211 s pour la compilation. Le reste est extérieur au chronomètre du build. DinD termine en 1,099 s. Sur arm64, BuildKit rootless gagne cinq fois après modification.

### Protocole

- Huit Dockerfiles complets du dépôt, avec les commandes réelles de Node Alpine, multistage Alpine, Go, npm, Redis, Python, nginx et PostgreSQL. Pour chaque projet, cache neuf puis reconstruction identique puis ajout d’un saut de ligne à une entrée copiée (ajout d’un fichier index.js pour npm). L’archive Docker est produite à chaque fois. Les tailles diffèrent selon les moteurs. Aucun push de l’image finale.
- Les temps incluent le client et l’export. Flashbake et Kaniko utilisent un conteneur jetable à chaque invocation, création et suppression comprises. Les démons DinD et BuildKit sont prêts avant le chronométrage. Leur état est recréé entre projets. Les images des moteurs sont déjà présentes. Flashbake réutilise un volume local par projet, Kaniko un registre privé par projet avec cache des copies. Les performances du registre de base et les coûts de suppression ne sont pas isolés. Le résultat ne mesure pas un gain intrinsèque du seul moteur.
- AMD64 sur Debian 13 dans un LXC Proxmox non privilégié, Ryzen 7 5800X, 4 vCPU, 8 Gio, Docker 26.1.5. Flashbake et Kaniko utilisent les capacités Docker par défaut. DinD utilise un conteneur privilégié et un socket Unix interne. BuildKit rootless échoue même avec seccomp et AppArmor relâchés, car newuidmap ne peut pas écrire uid_map. Le fork Chainguard de Kaniko a été compilé depuis la révision 3673df7a4880953bf5274f588b7f09da3f2f00af. Le registre de l’image précompilée a refusé le pull.
- ARM64 local sous Linux OrbStack. Le conteneur Flashbake utilise le profil Docker par défaut. BuildKit rootless utilise seccomp et AppArmor désactivés et le mode sans sandbox de processus. Les deux moteurs utilisent des volumes Linux pour les entrées. Des essais précédents par partage de fichiers macOS ont échoué avec « source changed » et sont exclus. Un test kind a partagé cet hôte durant une partie de la campagne. Les mesures précèdent la dernière modification du verrou entre le premier et le dernier RUN des branches concurrentes.
- Les archives et les journaux attestent la construction. Le contrôle détaillé des UID, GID et modes porte sur les couches OCI de Flashbake. Les implémentations de cache et de montages diffèrent entre moteurs.

### Reproduction (script mis à jour avec les temps séparés)

Utiliser un hôte Docker de test isolé. Le choix explicite de dind démarre un démon privilégié. Préparer l’image fb-pod:test selon [le guide](../../docs/pod-mode.md). Pour Kaniko, compiler le fork avec CGO_ENABLED=0 pour Linux, placer le binaire executor dans un contexte vide et construire [l’image de mesure](Dockerfile.kaniko) sous le nom fb-kaniko:test. La variable POD_CASES permet de sélectionner une liste de chemins relatifs à examples, séparés par des virgules.

```sh
python3 scripts/bench-pod.py logs-amd64 flashbake kaniko dind
python3 scripts/bench-pod.py logs-arm64 flashbake rootless
```
