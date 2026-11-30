# Native RAGE Memory Backend

## Descripteurs RAGE

Le mode `VICTORY_NRMB_DESCRIPTORS=check` installe 14 interceptions sur l'image
retail 1.0.2.1 après vérification de son BLAKE3 et des signatures des fonctions.
Les fonctions d'origine effectuent leurs écritures, puis les interceptions
publient les slots concernés. Les écritures via le device D3D12.X sont aussi
enregistrées. Le scan du build 176 continue à mettre à jour les descripteurs
D3D12. Le contrôle compare ses observations aux publications par slot.

Les tables et les constantes ordinaires partagent l'anneau RAGE. Les changements
que le scan observe dans l'anneau ont leur propre compteur, une fois que
l'initialisation RAGE a identifié les régions de descripteurs.

Le build 178 publie les écritures du device dès la mise à jour des slots du
titre. Une copie publie sa plage avant la première mise à jour des descripteurs
hôtes. Les écarts donnent les mots d'identification de la vue relevés lors
des deux lectures du scan. Le CSV compte les écarts qui ne touchent que les
autres octets du record dans `nrmb_descriptor_missed_tail_only_cumulative`.

Depuis le build 179, le contrôle prélève les notifications avant de demander
les pages modifiées. Une écriture publiée après la lecture de son slot reste
disponible pour le tour suivant, même si le scan vient de comparer une valeur
précédente du même slot. Si la collecte des pages échoue, le contrôle remet les
notifications dans les bitmaps et attend la prochaine collecte réussie.

Sources de la cartographie des écritures
[RHI map](https://github.com/cyberclanker/victory-rhi/blob/974deee3e5a569c76f03ae9c8bc31e64eae98d9f/docs/rhi-map.md)
et [RHI replacement plan](https://github.com/cyberclanker/victory-rhi/blob/974deee3e5a569c76f03ae9c8bc31e64eae98d9f/docs/rhi-replacement-plan.md).

## Comparaison avec le build 176

Utiliser le build diagnostics et la configuration habituelle sur Windows 11
avec l'i7-7700K, la RX 6750 XT 12 Go et 16 Go de RAM. Garder la même configuration
graphique et désactiver la génération d'images dans le port et le pilote.
Relever 30 secondes au début du prologue une fois le personnage contrôlable,
sans déplacement du personnage ni de la caméra. Relever d'abord les mesures
sur le build 176, puis activer le mode contrôle sur le build à vérifier.

```cmd
set "VICTORY_NRMB_DESCRIPTORS=check"
set "VICTORY_FG=0"
set "VICTORY_LOG=info,victory_gpu::frame=debug"
```

- Calculer le FPS natif et les frametimes p50, p95 et p99 à partir des
  horodatages des lignes `victory_gpu::frame: … present`. Comparer la même
  fenêtre de jeu et vérifier le rendu.
- Lire le working set, le commit privé et les segments DXGI local et partagé
  dans `memory_audit.csv`.
- Relever les octets envoyés et rapatriés des buffers en VRAM dans les lignes
  `host copies in the card's memory`. Les octets de préparation CPU et les
  octets modifiés à la recopie décrivent d'autres étapes du transfert.
- Relever le temps sans travail du port en file GPU dans
  `the card's clock per frame`.
- Vérifier dans le CSV que le contrôle est actif, que le heap principal a été
  identifié et que ses compteurs de changements et de publications avancent.
  Avant de retirer le scan d'une région, vérifier les slots sans publication
  (`nrmb_descriptor_missed_cumulative`), ceux en attente du tour suivant, les
  heaps non suivis et les échecs de lecture ou de collecte des pages. Refaire le contrôle en
  mouvement et pendant le streaming pour exercer d'autres chemins d'écriture.
