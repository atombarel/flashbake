# Images officielles : Flashbake contre Docker BuildKit

Données brutes : [`public/`](public/) · Dockerfiles : [`examples/public/`](../examples/public/) · Protocole : [method.md](method.md)

360 builds mesurés le 2026-12-19 sur le LXC Debian 13 (4 vCPU Ryzen 7 5800X, 4 Gio), Docker 29.10.2. 10 passages par moteur et par cellule. Chaque sortie a été vérifiée : mêmes fichiers ajoutés (SHA-256, mode, UID, GID), même configuration d'exécution, mêmes couches de base.

Valeurs : médiane Flashbake / médiane Docker en ms, puis le facteur (Docker ÷ Flashbake, plus grand = Flashbake plus rapide).

| Image | Base (gzip) | Dockerfile |
| --- | --- | --- |
| `node:24-slim` | 78 Mio, 5 couches | `COPY`, `RUN node --check`, `chown`, `USER node` |
| `python:3.13-slim` | 41 Mio, 4 couches | `COPY`, `RUN compileall && useradd` |
| `nginx:1.29` | 60 Mio, 7 couches | 2 `COPY`, `RUN nginx -t` |
| `redis:8` | 56 Mio, 7 couches | `COPY`, `RUN redis-server --version && chown` |
| `postgres:17` | 160 Mio, 13 couches | `COPY` initdb, `RUN localedef` (exemple de la doc officielle) |
| `golang:1.25` | 291 Mio, 7 couches | multi-stage, `go build` avec cache monté, final `FROM scratch` |

## Base seule en cache, aucune étape réutilisable

| Image | `oci` | `load` | `docker-base` |
| --- | --- | --- | --- |
| node | 613 / 1524 (2,5×) | 746 / 682 (0,9×) | 1256 / 685 (0,5×) |
| python | 474 / 1159 (2,4×) | 609 / 725 (1,2×) | 901 / 754 (0,8×) |
| nginx | 425 / 1266 (3,0×) | 557 / 644 (1,2×) | 967 / 635 (0,7×) |
| redis | 378 / 1192 (3,2×) | 485 / 554 (1,1×) | 1442 / 711 (0,5×) |
| postgres | 1848 / 3535 (1,9×) | 1970 / 1610 (0,8×) | 3071 / 1569 (0,5×) |
| golang | 8799 / 7773 (0,9×) | 8806 / 7189 (0,8×) | 10684 / 7107 (0,7×) |

## Rebuild à chaud (rien n'a changé)

| Image | `oci` | `load` | `docker-base` |
| --- | --- | --- | --- |
| node | 46 / 1070 (23×) | 34 / 210 (6,2×) | 34 / 207 (6,1×) |
| python | 22 / 666 (30×) | 34 / 199 (5,8×) | 35 / 202 (5,7×) |
| nginx | 28 / 883 (31×) | 38 / 215 (5,7×) | 39 / 234 (6,0×) |
| redis | 28 / 820 (29×) | 37 / 209 (5,6×) | 38 / 261 (6,9×) |
| postgres | 71 / 2087 (29×) | 48 / 321 (6,7×) | 47 / 233 (5,0×) |
| golang | 29 / 239 (8,1×) | 58 / 209 (3,6×) | 57 / 258 (4,5×) |

## Lecture

- **À chaud, Flashbake gagne partout** : 22 à 71 ms, contre 200 ms à 2 s pour Docker.
- **Export OCI, base seule** : Flashbake est 2 à 3× plus rapide, sauf golang, où la compilation Go domine les deux moteurs.
- **Chargement dans Docker, base seule** : c'est à peu près à égalité. Flashbake perd sur node, postgres et golang. La différence ne se joue pas à armes égales : après un `docker pull`, Docker conserve le système de fichiers de la base déjà décompressé, alors que Flashbake ne dispose que des blobs gzip et doit les décompresser avant le premier `RUN` (160 à 290 Mio pour postgres et golang). `flashbake pull --unpack` supprime ce coût. Il faudra le mesurer sur ces images.
- **Base présente uniquement dans Docker** : Docker gagne nettement (0,5 à 0,8×), parce que Flashbake doit d'abord extraire la base par le socket Docker. C'est le prochain chantier de performance.

## Écarts de compatibilité trouvés et corrigés pendant cette série

1. Un fichier que OverlayFS a recopié sans modification (`/etc/.pwd.lock` après `useradd`) était inclus dans la couche. BuildKit l'omet. Flashbake l'omet aussi désormais.
2. Avec `FROM scratch`, BuildKit écrit `WorkingDir: "/"` dans la configuration. Flashbake fait maintenant de même.
3. Un `ENTRYPOINT` sans `CMD` écrivait `"Cmd": null`. BuildKit supprime la clé, et Flashbake aussi désormais.

## Reproduire

```sh
for mode in oci load docker-base; do
  for c in pub-node pub-python pub-nginx pub-redis pub-postgres pub-golang; do
    sudo python3 scripts/bench-linux.py --user tester --runs 10 --mode "$mode" --cases "$c"
  done
done
```
