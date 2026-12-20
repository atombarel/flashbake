# Construction et publication d’images sur Kubernetes

[English](README.md) · [Reproduire les mesures (anglais)](kubernetes/README.md) · [Résultats et étendues](kubernetes/results.json)

Après modification du code, Flashbake obtient la médiane la plus basse pour les six scénarios. Sans changement, BuildKit avec cache de registre est le plus rapide pour npm, Go, Python et Debian. Flashbake avec cache de registre arrive en tête pour Node.js déjà compilé et le site statique.

Chaque construction s’exécute seule dans un pod neuf sans quota CPU. Le **gras** indique la médiane la plus basse de chaque colonne. Les trois premières lignes utilisent les réglages de cache par défaut. Les suivantes utilisent un cache de registre.

## Application Node.js déjà compilée (COPY uniquement)

Médiane en secondes, construction et publication · 3 mesures par cellule.

| Moteur | À froid | Code modifié | Sans changement | Dépendances modifiées |
|---|---:|---:|---:|---:|
| Docker-in-Docker | 62,30 | 60,76 | 61,24 | 60,74 |
| Kaniko | 56,06 | 55,94 | 55,55 | 56,36 |
| Flashbake | **9,78** | 9,35 | 7,46 | 9,82 |
| BuildKit + cache de registre | 49,85 | 53,67 | 7,21 | 52,75 |
| BuildKit + cache de registre + `COPY --link` | 28,58 | 24,96 | 7,27 | 28,99 |
| Kaniko + cache de registre | 63,69 | 63,56 | 63,64 | 63,61 |
| Flashbake + cache de registre | 9,96 | **7,00** | **3,94** | **8,28** |

Ubuntu 24.04 avec Node.js 22 et les outils de compilation, environ 597 Mo décompressés. Les dépendances restaurées représentent 425 Mo et 32 186 fichiers. Le Dockerfile copie `node_modules`, puis tout le contexte. Un fichier témoin de cette arborescence simule le changement de dépendances. Le meilleur temps de BuildKit après modification du code utilise `COPY --link` deux fois.

## Node.js avec npm ci

Médiane en secondes, construction et publication · 3 mesures par cellule.

| Moteur | À froid | Code modifié | Sans changement | Dépendances modifiées |
|---|---:|---:|---:|---:|
| Docker-in-Docker | 7,44 | 7,18 | 7,06 | 6,93 |
| Kaniko | 6,96 | 7,16 | 6,98 | 7,05 |
| Flashbake | **2,29** | 2,30 | 2,26 | **2,29** |
| BuildKit + cache de registre | 7,02 | 4,93 | **0,33** | 5,93 |
| Kaniko + cache de registre | 7,11 | 4,14 | 4,03 | 7,01 |
| Flashbake + cache de registre | 2,32 | **0,75** | 0,72 | 2,39 |

Node.js 22 slim installe Express, Axios et Lodash à partir du fichier de verrouillage avant de copier le serveur. On ajoute ensuite Chalk.

## Go en plusieurs étapes vers distroless

Médiane en secondes, construction et publication · 3 mesures par cellule.

| Moteur | À froid | Code modifié | Sans changement | Dépendances modifiées |
|---|---:|---:|---:|---:|
| Docker-in-Docker | 19,54 | 19,83 | 19,47 | 19,76 |
| Kaniko | 25,67 | 25,96 | 25,50 | 25,66 |
| Flashbake | **7,36** | **7,17** | 7,15 | **7,48** |
| BuildKit + cache de registre | 22,40 | 21,18 | **0,45** | 21,29 |
| Kaniko + cache de registre | 25,70 | 25,66 | 14,90 | 25,63 |
| Flashbake + cache de registre | 8,16 | 8,07 | 1,55 | 8,00 |

Go 1.24 compile deux petits fichiers sans CGO. Seul l’exécutable rejoint l’image distroless. Les deux modifications imposent une recompilation.

## Python avec pip

Médiane en secondes, construction et publication · 3 mesures par cellule.

| Moteur | À froid | Code modifié | Sans changement | Dépendances modifiées |
|---|---:|---:|---:|---:|
| Docker-in-Docker | 6,30 | 6,34 | 5,88 | 6,23 |
| Kaniko | 5,66 | 5,67 | 5,66 | 5,86 |
| Flashbake | 2,67 | 2,65 | 2,62 | **2,69** |
| BuildKit + cache de registre | 5,70 | 3,16 | **0,29** | 5,41 |
| Kaniko + cache de registre | 5,67 | 2,75 | 2,87 | 5,89 |
| Flashbake + cache de registre | **2,65** | **0,55** | 0,52 | 2,79 |

Python 3.12 slim installe Requests puis copie le script. On ajoute ensuite Click.

## Debian avec apt-get

Médiane en secondes, construction et publication · 3 mesures par cellule.

| Moteur | À froid | Code modifié | Sans changement | Dépendances modifiées |
|---|---:|---:|---:|---:|
| Docker-in-Docker | 19,93 | 20,11 | 20,19 | 19,96 |
| Kaniko | 18,96 | 18,73 | 18,65 | 19,19 |
| Flashbake | **14,77** | 14,79 | 14,88 | **15,21** |
| BuildKit + cache de registre | 16,80 | 4,08 | **0,21** | 16,72 |
| Kaniko + cache de registre | 19,26 | 6,76 | 6,82 | 19,82 |
| Flashbake + cache de registre | 14,93 | **1,30** | 1,27 | 15,73 |

Debian bookworm-slim installe Git, curl, les certificats et Python puis copie un fichier de révision. On ajoute ensuite jq.

## Site statique

Médiane en secondes, construction et publication · 3 mesures par cellule.

| Moteur | À froid | Code modifié | Sans changement | Dépendances modifiées |
|---|---:|---:|---:|---:|
| Docker-in-Docker | 0,91 | 0,91 | 0,89 | 0,87 |
| Kaniko | 0,70 | 0,70 | 0,70 | 0,71 |
| Flashbake | **0,21** | **0,20** | 0,18 | **0,20** |
| BuildKit + cache de registre | 0,70 | 0,68 | 0,20 | 0,66 |
| Kaniko + cache de registre | 0,73 | 0,69 | 0,36 | 0,76 |
| Flashbake + cache de registre | 0,23 | 0,24 | **0,11** | 0,24 |

Alpine concatène le CSS et le HTML dans une instruction RUN. L’image finale part de scratch. Les deux modifications concernent respectivement le HTML et le CSS.

![Code modifié par moteur](kubernetes/source.fr.svg)

## Méthode

Le 20 décembre 2026, nous avons exécuté 444 constructions sur un seul nœud RKE2 Linux amd64 équipé de 12 CPU, de 32 Go de RAM, de containerd et d’un volume Longhorn sur SSD à une réplique. Chaque pod demandait 500 millicœurs avec un plafond mémoire de 8 Gio. Aucun bridage artificiel des entrées-sorties. Le pic mémoire le plus élevé était proche de 4 Go.

Le chronomètre démarre dans le pod juste avant la commande de construction et s’arrête après publication et export du cache. Les temps de démarrage du pod et du démon sont mesurés séparément. Chaque répétition utilise son propre dépôt et enchaîne construction à froid, modification du code, reconstruction identique puis modification des dépendances. Avant chaque mesure, le système reçoit une demande d’éviction des fichiers du contexte du cache de pages. Les bases ont été répliquées une fois dans un registre du même espace de noms. Les installations de paquets utilisent toujours le réseau.

| Configuration | Exécution et stockage pour les six scénarios |
|---|---|
| Docker-in-Docker | Nouveau démon privilégié, construction puis publication sans import de cache. Données Docker et containerd sur Longhorn. |
| BuildKit | Nouveau démon autonome privilégié, buildctl avec publication et cache de registre en mode max. État sur Longhorn. La création d’espaces de noms utilisateur était refusée dans un pod ordinaire. |
| Flashbake | Capacités par défaut et seccomp RuntimeDefault. Stockage sur Longhorn. Aucune extraction de la racine pour COPY seul. RUN s’exécute dans la couche locale du conteneur. Cache de registre en mode max pour la variante avec cache. |
| Kaniko | Même configuration sans privilèges. Extraction locale même pour COPY seul. Fichiers temporaires et /kaniko sur Longhorn. La variante avec cache utilise un dépôt dédié et des instantanés complets. Le réglage du cache COPY reste celui par défaut. |

Tous les contextes, les données du registre et les répertoires temporaires montés résident sur Longhorn. Lors de la première grosse construction Kaniko, la couche inscriptible a augmenté de 1,107 Go. L’espace libre du système de fichiers du nœud a varié de moins de 0,3 Mo. Cette différence de stockage compte dans la comparaison.

### Versions et vérification

- Flashbake 0.1.0 au commit `d73cc734124f04fb77e87e7fa69c813018e73760`. Une recompilation après les mesures a reproduit le SHA-256 du binaire testé `f85c9cc87774d01e890fa85f907bdb9eb6dde8c39eddd19f3ec74ed529a911cf`.
- Docker Engine et CLI 29.10.2, buildx 0.39.1. Buildkitd autonome et buildctl 0.35.2.
- Kaniko de Chainguard `3673df7a4880953bf5274f588b7f09da3f2f00af`. L’accès anonyme à l’image renvoyait HTTP 403. Nous avons donc compilé l’exécuteur sans modification avec Go 1.26.8. Les versions des images des démons ont été contrôlées séparément après les mesures.

Pour chaque image, nous avons récupéré la configuration et les couches, contrôlé leurs tailles et empreintes et vérifié les identifiants des couches décompressées. La comparaison des fichiers applicatifs sélectionnés porte sur le contenu, le type, les liens, le mode et les identifiants numériques du propriétaire et du groupe. La variante avec lien modifie le Dockerfile copié. Les empreintes concordent si on exclut uniquement son contenu. Pour Debian, le point d’entrée est vide ou absent. Pour le site statique, le répertoire de travail vaut la racine ou reste indéfini. Ces vérifications partielles ne prouvent pas l’équivalence de tout le système de fichiers à l’exécution.

### Pourquoi les mesures sont séquentielles

Chaque essai de calibration a été réalisé une fois, en parallèle d’une construction Docker à froid sur un second PVC. Tous les ralentissements dépassent le seuil de 5 %. Ces mesures restent hors référence.

| Node.js déjà compilé | Médiane seule (s) | En parallèle (s) | Écart |
|---|---:|---:|---:|
| Docker à froid | 62,30 | 69,49 | +11,5 % |
| BuildKit, code modifié | 53,67 | 70,60 | +31,5 % |
| Flashbake, code modifié | 9,35 | 13,24 | +41,6 % |
| Flashbake avec cache, sans changement | 3,94 | 5,72 | +45,2 % |

## Comparaison complémentaire · limite de 4 CPU par tâche

Application Node.js déjà compilée (COPY uniquement). Série antérieure distincte, sans Kaniko ni variante avec lien.

Médiane en secondes, construction et publication · 5 mesures par cellule.

| Moteur | À froid | Code modifié | Sans changement | Dépendances modifiées |
|---|---:|---:|---:|---:|
| Docker-in-Docker | 62,62 | 60,72 | 61,28 | 61,56 |
| Flashbake | 12,32 | 11,70 | 9,21 | 12,17 |
| BuildKit + cache de registre | 50,42 | 54,49 | 7,39 | 53,28 |
| Flashbake + cache de registre | **12,23** | **8,38** | **5,29** | **9,79** |

## Limites

- Le gain de temps a un coût en espace. Après modification du code Node.js déjà compilé, les couches compressées pèsent 445 Mo avec Flashbake et 310 Mo avec Docker. Les deux instructions COPY incluent les dépendances. Flashbake envoie 121 Mo contre 106 Mo pour Docker et reçoit 204 Mo sans cache contre 1 Mo avec cache.
- Le cache de registre peut ralentir la construction. Après modification du code Go, Flashbake prend 8,07 s avec cache et 7,17 s sans cache. Sans changement, BuildKit prend 0,45 s contre 1,55 s pour Flashbake avec cache.
- Trois mesures sur un nœud partagé ne permettent pas de prédire les performances ailleurs. L’éviction du cache de pages reste indicative. Les compteurs disque couvrent les écritures imputées à la tâche sur le périphérique Longhorn à la fin de la commande. Ils excluent la racine locale, le registre et les écritures différées. Les compteurs réseau incluent tout le trafic du pod.
- Les [données brutes](kubernetes/raw/) et [statistiques](kubernetes/results.json) donnent les extrêmes, le démarrage, le temps CPU, la mémoire, le trafic et la taille des images selon les mesures disponibles. La série antérieure à 4 CPU ne détaille ni le temps CPU ni le démarrage du démon. [Guide de reproduction et de comparaison en anglais](kubernetes/README.md).
