> Série historique · [Protocole actuel](../README.fr.md)

# Builds à froid et après modification du code

Durées médianes en millisecondes sur trois essais par moteur et par scénario, du lancement de la commande à la fin de l’export OCI gzip. [Les 36 mesures](results.csv) incluent le détail par étape.

| Image de base | Flashbake à froid | Docker à froid | Flashbake à chaud | Docker à chaud |
| --- | ---: | ---: | ---: | ---: |
| [`golang:1.25`](../../examples/public/golang/Dockerfile) | 9840 | 17201 | 394 | 1199 |
| [`node:24-slim`](../../examples/public/node/Dockerfile) | 1805 | 8138 | 75 | 1834 |
| [`python:3.13-slim`](../../examples/public/python/Dockerfile) | 1476 | 4575 | 153 | 1590 |

À froid, les deux moteurs partent de stockages vides et téléchargent les mêmes couches depuis Docker Hub. À chaud, une modification de la réponse du programme force une nouvelle exécution de `COPY` et de `RUN`. Les couches de base et le cache de compilation Go restent disponibles. Les moteurs passent l’un après l’autre, dans un ordre alterné. Le démarrage des démons Docker et les contrôles du résultat sont hors chronomètre.

Go compile un binaire et le copie dans une image `scratch`. Node vérifie la syntaxe du serveur. Python compile les modules et crée un utilisateur. Ces deux derniers exemples exportent la base complète et n’installent aucune dépendance npm ou pip. Les temps Docker ont varié sensiblement, notamment sur Node. Ces résultats décrivent les exemples et la machine testés.

## Lecture des mesures

- `startup_and_base_ms` comprend le lancement, la résolution et les téléchargements jusqu’à la dernière couche reçue, ou l’accès à la base locale à chaud.
- `remaining_extraction_ms` mesure le temps restant avant que la base soit prête. La partie de l’extraction qui chevauche le téléchargement est déjà comptée dans la première durée.
- `sources_ms`, `run_ms` et `finalization_and_export_ms` couvrent la préparation des sources, l’instruction `RUN` et la fin du build, dont le `COPY --from` pour Go. Les limites des étapes sont estimées à partir des traces.
- `output_check` identifie la configuration d’exécution et les fichiers ordinaires ajoutés, avec leurs propriétaires, permissions et empreintes. Les contrôles concordent entre moteurs pour chaque paire.

Mesures du 19 décembre 2026 sur Linux amd64, Ryzen 7 5800X, 4 vCPU, Docker 29.10.2 et Buildx 0.39.1. Flashbake tourne sans privilèges avec gzip niveau 2 pour les nouvelles couches exportées. Docker utilise son réglage gzip par défaut. Empreinte SHA-256 du binaire Flashbake mesuré `9bf493b360bb897117a4fc4958a7ad11c468a516b55d306d2888a52ac2afdb0c`.
