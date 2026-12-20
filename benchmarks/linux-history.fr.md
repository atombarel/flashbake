> Archives · [Protocole actuel](README.fr.md)

# Flashbake et Docker BuildKit sur Linux x86-64

[Graphique interactif hors ligne](report.html) · [Protocole et vérifications](method.md)

2160 builds mesurés le 2026-12-19, avec 20 passages par moteur dans chaque cellule. Les colonnes donnent la médiane et le p95 en millisecondes. Le facteur divise la médiane Docker par la médiane Flashbake.

Machine de test sous Linux 7.0.14-25-pve, AMD Ryzen 7 5800X 8-Core Processor, 4 vCPU. Docker 29.10.2, Buildx v0.39.1, BuildKit v0.35.2, crun version 1.21. Binaire mesuré `sha256:02c7c24f5fbfe6ae05452f81cb4c528f0bd037480c603b8da21402f5badf6d08`.

Les sept premiers cas utilisent Alpine. Les autres utilisent l’image Node officielle. Les temps comprennent le démarrage du processus et la sortie demandée. Les données restent propres à ces Dockerfiles, à cette machine et à ces versions.

Une [série complémentaire de 300 builds Flashbake](memory.md) mesure l’effet de la RAM et le coût de la préextraction.

## Premier build avec la base seule

Chaque colonne compte des scénarios distincts. Un p95 sous 50 ms indique que 95 % des durées observées sont sous ce seuil. La dernière colonne signale les cas où la médiane de Docker est meilleure.

| Sortie | Médiane Flashbake < 50 ms | p95 Flashbake < 50 ms | Docker plus rapide |
| --- | ---: | ---: | --- |
| Archive OCI | 6/9 | 6/9 | Aucun cas |
| Image chargée dans Docker | 0/9 | 0/9 | Aucun cas |
| Base initiale dans Docker seul | 0/9 | 0/9 | Node, 2 RUN · npm ci + build |

## Archive OCI

Chaque commande écrit une archive OCI gzip complète. Flashbake tourne sans privilèges et sans accès à Docker.

### Base en cache, aucune étape

| Scénario | Flashbake p50 | Flashbake p95 | Docker p50 | Docker p95 | Facteur |
| --- | ---: | ---: | ---: | ---: | ---: |
| COPY --link 8 o | 4,5 | 4,9 | 358,4 | 387,5 | 79,5× |
| COPY 8 o | 20,2 | 21,2 | 364,1 | 403,6 | 18,1× |
| COPY 1 Mio | 31,0 | 32,4 | 405,4 | 419,3 | 13,1× |
| COPY 256 fichiers | 28,2 | 31,0 | 442,2 | 490,8 | 15,7× |
| RUN echo | 36,0 | 37,4 | 417,5 | 461,3 | 11,6× |
| Multi-stage | 45,4 | 48,6 | 637,1 | 687,6 | 14,0× |
| 30 instructions | 95,2 | 102,1 | 2056,2 | 2229,6 | 21,6× |
| Node, 2 RUN | 468,5 | 491,0 | 1351,0 | 1476,0 | 2,9× |
| npm ci + build | 948,4 | 1002,6 | 1895,8 | 1942,0 | 2,00× |

### Rebuild à chaud

| Scénario | Flashbake p50 | Flashbake p95 | Docker p50 | Docker p95 | Facteur |
| --- | ---: | ---: | ---: | ---: | ---: |
| COPY --link 8 o | 4,2 | 4,3 | 223,0 | 237,2 | 53,7× |
| COPY 8 o | 4,5 | 5,4 | 223,8 | 264,7 | 49,4× |
| COPY 1 Mio | 5,6 | 6,6 | 235,6 | 258,0 | 41,8× |
| COPY 256 fichiers | 7,8 | 11,0 | 225,4 | 247,3 | 28,8× |
| RUN echo | 4,1 | 4,6 | 222,9 | 231,9 | 53,7× |
| Multi-stage | 4,9 | 5,3 | 232,9 | 253,1 | 47,6× |
| 30 instructions | 5,4 | 5,7 | 356,2 | 398,8 | 65,9× |
| Node, 2 RUN | 29,2 | 33,1 | 874,4 | 938,3 | 30,0× |
| npm ci + build | 33,4 | 37,0 | 889,8 | 975,7 | 26,6× |

Mesures et traces [Alpine](linux-amd64-oci.json) et [Node](linux-amd64-node-oci.json).

## Image chargée dans Docker

Les deux commandes produisent une image locale utilisable par docker run. Au départ, chaque moteur possède la base.

### Base en cache, aucune étape

| Scénario | Flashbake p50 | Flashbake p95 | Docker p50 | Docker p95 | Facteur |
| --- | ---: | ---: | ---: | ---: | ---: |
| COPY --link 8 o | 123,0 | 193,8 | 446,0 | 492,4 | 3,6× |
| COPY 8 o | 147,0 | 182,7 | 446,4 | 490,3 | 3,0× |
| COPY 1 Mio | 138,8 | 147,1 | 371,7 | 433,8 | 2,7× |
| COPY 256 fichiers | 149,6 | 172,8 | 423,9 | 506,2 | 2,8× |
| RUN echo | 129,2 | 142,1 | 387,3 | 406,3 | 3,0× |
| Multi-stage | 163,9 | 173,6 | 626,4 | 688,1 | 3,8× |
| 30 instructions | 659,5 | 728,9 | 2270,4 | 2408,1 | 3,4× |
| Node, 2 RUN | 612,1 | 657,7 | 751,3 | 815,7 | 1,23× |
| npm ci + build | 1020,1 | 1038,7 | 1234,2 | 1317,1 | 1,21× |

### Rebuild à chaud

| Scénario | Flashbake p50 | Flashbake p95 | Docker p50 | Docker p95 | Facteur |
| --- | ---: | ---: | ---: | ---: | ---: |
| COPY --link 8 o | 27,2 | 32,0 | 250,4 | 282,4 | 9,2× |
| COPY 8 o | 27,9 | 32,7 | 230,4 | 270,6 | 8,3× |
| COPY 1 Mio | 27,7 | 32,8 | 179,4 | 220,7 | 6,5× |
| COPY 256 fichiers | 31,0 | 33,9 | 182,5 | 203,7 | 5,9× |
| RUN echo | 27,5 | 32,1 | 181,8 | 226,2 | 6,6× |
| Multi-stage | 28,6 | 32,3 | 194,8 | 217,6 | 6,8× |
| 30 instructions | 39,4 | 42,6 | 244,8 | 294,9 | 6,2× |
| Node, 2 RUN | 29,7 | 32,4 | 205,2 | 235,7 | 6,9× |
| npm ci + build | 34,1 | 39,1 | 213,9 | 248,0 | 6,3× |

Mesures et traces [Alpine](linux-amd64-load.json) et [Node](linux-amd64-node-load.json).

## Base initiale dans Docker seul

Au premier build, Flashbake récupère la base depuis Docker. Le temps inclut la récupération et le chargement de la nouvelle image dans Docker.

### Base en cache, aucune étape

| Scénario | Flashbake p50 | Flashbake p95 | Docker p50 | Docker p95 | Facteur |
| --- | ---: | ---: | ---: | ---: | ---: |
| COPY --link 8 o | 153,2 | 165,6 | 349,8 | 403,4 | 2,3× |
| COPY 8 o | 171,1 | 185,7 | 355,3 | 404,5 | 2,1× |
| COPY 1 Mio | 196,4 | 217,6 | 376,4 | 414,7 | 1,92× |
| COPY 256 fichiers | 235,3 | 289,8 | 480,0 | 523,9 | 2,0× |
| RUN echo | 167,0 | 216,3 | 389,0 | 433,1 | 2,3× |
| Multi-stage | 202,8 | 220,9 | 630,6 | 658,2 | 3,1× |
| 30 instructions | 703,7 | 772,2 | 2257,0 | 2396,5 | 3,2× |
| Node, 2 RUN | 1099,4 | 1629,7 | 790,3 | 1070,3 | 0,72× |
| npm ci + build | 1429,7 | 1548,3 | 1217,4 | 1258,0 | 0,85× |

### Rebuild à chaud

| Scénario | Flashbake p50 | Flashbake p95 | Docker p50 | Docker p95 | Facteur |
| --- | ---: | ---: | ---: | ---: | ---: |
| COPY --link 8 o | 26,7 | 29,0 | 183,0 | 200,2 | 6,8× |
| COPY 8 o | 27,9 | 30,3 | 184,5 | 200,3 | 6,6× |
| COPY 1 Mio | 28,5 | 30,8 | 185,7 | 207,9 | 6,5× |
| COPY 256 fichiers | 30,8 | 36,5 | 183,0 | 905,6 | 5,9× |
| RUN echo | 27,9 | 31,4 | 183,5 | 203,5 | 6,6× |
| Multi-stage | 29,9 | 34,9 | 204,8 | 215,6 | 6,9× |
| 30 instructions | 37,7 | 41,4 | 242,4 | 266,0 | 6,4× |
| Node, 2 RUN | 30,0 | 32,4 | 208,1 | 236,8 | 6,9× |
| npm ci + build | 32,6 | 34,6 | 210,7 | 227,9 | 6,5× |

Mesures et traces [Alpine](linux-amd64-docker-base.json) et [Node](linux-amd64-node-docker-base.json).

## Manifestes Linux amd64 contrôlés

- `alpine:3.22` · `sha256:9db2934886712d877c932e07249c75a59e6ca27adfbccc05261987a17bef2d63`
- `node:24-alpine` · `sha256:315dfd2667ee8871f17e3ff68ceb3712a85c42f50356853103d1d341e7b5fb70`

> Note : les fichiers JSON bruts, `baseline/` et `legacy/` ont été produits avant le renommage du projet (ancien nom de travail « rivet »). Les données sont conservées telles quelles pour garder `inputs.sha256` valide.
