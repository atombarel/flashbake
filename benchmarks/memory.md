# Quel gain apporte la mémoire sur un premier build ?

[Résultats face à Docker](README.md) · [Graphique](report.html) · [Données brutes](linux-amd64-memory.json) · [Programme](../scripts/bench-memory.py)

Chaque cellule correspond à 20 commandes Flashbake Linux amd64 exécutées sans privilèges, avec le même binaire que le comparatif Docker. Chaque build part d’un nouveau cache sans résultat d’étape et écrit une archive OCI gzip complète. Les trois réglages passent à tour de rôle en première position.

## Temps du build en millisecondes

Les colonnes indiquent la médiane et le p95. Les deux premiers réglages partent des seuls blobs compressés, de la référence et de la configuration de la base. Le dernier réutilise le système de fichiers de la base et ses index, préparés par `flashbake pull --unpack`. Le coût de cette opération hors ligne est indiqué séparément.

| Cas | 64 Mio | Automatique | Base déjà extraite | Préparation seule |
| --- | ---: | ---: | ---: | ---: |
| COPY 8 o | 19,6 / 19,8 | 19,5 / 19,9 | 4,5 / 4,7 | 28,8 / 29,2 |
| RUN echo | 35,5 / 38,5 | 36,3 / 37,7 | 15,6 / 16,1 | 29,7 / 32,9 |
| Multi-stage | 44,7 / 45,1 | 45,4 / 45,9 | 24,9 / 25,8 | 29,0 / 30,1 |
| Node, 2 RUN | 490,3 / 496,6 | 460,4 / 498,8 | 99,8 / 115,8 | 399,7 / 412,8 |
| npm ci + build | 979,5 / 1005,9 | 946,8 / 988,1 | 591,9 / 647,3 | 403,0 / 429,8 |

## Occupation des couches temporaires

Le plafond est une limite du tmpfs par build. La colonne « occupé » indique les données de fichiers conservées dans ce tmpfs à la fin de la construction, en valeur médiane. Elle ne mesure ni la consommation totale de la machine, ni le pic de mémoire des commandes exécutées. Le nombre de passages sur disque compte les builds ayant dû extraire au moins une couche sur disque.

| Cas | Plafond auto (Mio) | Occupé auto (Mio) | Occupé à 64 Mio (Mio) | Disque auto | Disque à 64 Mio |
| --- | ---: | ---: | ---: | ---: | ---: |
| COPY 8 o | 0,0 | 0,0 | 0,0 | 0/20 | 0/20 |
| RUN echo | 1977,0 | 8,2 | 8,2 | 0/20 | 0/20 |
| Multi-stage | 1977,0 | 8,2 | 8,2 | 0/20 | 0/20 |
| Node, 2 RUN | 1973,0 | 170,4 | 13,5 | 0/20 | 20/20 |
| npm ci + build | 1975,0 | 173,0 | 16,1 | 0/20 | 20/20 |

`COPY` seul ne lance aucun worker de montage. Ses valeurs à zéro signifient qu’aucun tmpfs de couches n’a été créé. Pour les autres cas, le noyau continue à gérer son propre cache de pages, y compris pour les écritures sur disque.

Chaque archive est comparée par SHA-256 à la première sortie de son scénario, dont les couches, la configuration, les propriétaires et le contenu des fichiers ont été contrôlés. Les mêmes fichiers et la même configuration d’exécution sont requis dans les mesures Docker. `FLASHBAKE_TIMINGS=1` est activé pour les trois réglages de cette expérience. La comparaison principale garde cette instrumentation désactivée.

## Reproduire

Sur la même machine jetable que pour le [protocole principal](method.md), avec un utilisateur ordinaire nommé `tester`, ajouter la commande suivante avant la génération du rapport.

```sh
sudo python3 scripts/bench-memory.py --user tester --runs 20
```
