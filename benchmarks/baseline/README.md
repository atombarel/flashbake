> Série historique · [Protocole actuel](../README.fr.md)

# Première série Linux x86-64

Ces six fichiers JSON conservent les 1 920 mesures initiales du 19 décembre 2026 dans le même LXC Proxmox. Le binaire testé portait l’empreinte `sha256:9a05e774e0282c4203d4d23bb7c33e4f0dababfcf3e008bdc8896a349eda8d21`. Il utilisait un tmpfs limité à 64 Mio et transférait les couches de base au chargement dans Docker.

Cette version et la [version mesurée](../linux-history.fr.md) diffèrent aussi par la décompression gzip, le traitement des index, les montages OverlayFS et le chevauchement de la réception des couches avec leur extraction. Le temps entre ces deux séries ne permet donc pas d’isoler l’effet de la RAM. [L’expérience dédiée](../memory.md) compare les différents réglages sur le même binaire. Le cas `npm` a été ajouté après la première série.

La [copie du programme de mesure initial](bench-linux.py.txt) permet de contrôler le protocole et l’empreinte du script utilisée dans les JSON. Pour vérifier les résultats historiques et recalculer statistiques et graphique depuis les sources, exécuter la commande suivante.

```sh
python3 scripts/report.py --source benchmarks/baseline --out target/baseline-report
```
