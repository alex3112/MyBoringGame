# Native RAGE Memory Backend

Build 203 adds a direct RAM allocation path for eligible CPU-visible
committed buffers. Build 204 integrates it with the native executable
transformation, replacing the separate play launcher. See
[PC RAM backing](pc-memory.md) and [native executable](native-executable.md).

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

## Build 180 — pilote hybride par page

Le build 179 a observé 1 443 145 changements de descripteurs, dont 1 387
sans publication (aucun limité aux octets de fin du record). Les exemples
concernent des entrées de liste libre et des vues modifiées; le journal ne
permet pas d'attribuer tous les écarts à une fonction précise.

`VICTORY_NRMB_DESCRIPTORS=check` garde le comportement du build 179 et
mesure les pages candidates. `VICTORY_NRMB_DESCRIPTORS=hybrid` active un
pilote expérimental, après qualification dans la même session, uniquement
dans les pages de 4 Kio complètes des régions de descripteurs du heap
principal (pas dans l'anneau des constantes ni dans les autres heaps).
Il faut au moins huit tours distincts et 128 changements couverts, sans
écart confirmé pour la page. Les changements en attente n'accordent pas
de qualification. Les écritures publiées fournissent alors les plages
exactes à lire et traiter au lieu de tous les slots de la page. Le traitement
des descripteurs hôtes et les files de vieillissement restent inchangés.

Le write-watch reste actif pour le fallback. Un audit complet des pages
qualifiées toutes les 30 frames, indépendant du journal de pages modifiées,
contrôle aussi les écritures potentiellement ignorées. Une page modifiée
sans publication ou avec un changement en attente revient au scan complet
pour ce tour; un écart confirmé retire définitivement la page du pilote
pour la session et déclenche un scan de récupération. Les erreurs de
lecture retirent les pages déjà qualifiées. Pour éviter des lectures
fragmentées, une page avec au moins 64 slots publiés est également lue
en entier. Il s'agit d'une bascule expérimentale, pas d'une preuve
d'exhaustivité: une écriture manquée peut rester invisible jusqu'à l'audit.
Le mode check demeure le choix de référence.

Les cinq colonnes `nrmb_descriptor_pilot_*` et la ligne de log
`NRMB descriptor hybrid pilot totals` exposent la qualification, le
rejet et l'usage réel du pilote. Vérifier les compteurs d'écarts,
le rendu et la stabilité, puis mesurer les frametimes du prologue et
l'activité GPU. Si le pilote ne traite pas de pages, il n'y a pas de
bascule mesurable. Ne pas supprimer le write-watch avant validation.

## Build 181 — phase 2, backing natif du ring

Le build 180 montre un buffer historique de 174 Mio (dans une réservation
de 185 Mio), avec des uploads et des readbacks. Ce buffer contient le ring
et les deux régions auxiliaires; il ne faut pas le remplacer aveuglément
par un heap UPLOAD incapable de recevoir des écritures UAV.

Le nouveau mode `VICTORY_NRMB_RING=1` utilise le hook d'initialisation
retail déjà vérifié (il faut aussi `VICTORY_NRMB_DESCRIPTORS=check` ou
`hybrid`). Il sélectionne la réservation de pages physiques RAGE dans
l'initialiseur, sur son thread seulement. La réservation candidate est
limitée à 256 Mio; les appels XMem d'allocation de pages qui la suivent
reçoivent des pages d'une même section SEC_COMMIT, sans changer leurs
numéros, les adresses virtuelles ni les appels de mapping du titre.

Après l'initialisation, les globals RAGE doivent confirmer les bornes du
ring, l'égalité des bases CPU/GPU du titre et la présence des deux régions
auxiliaires. La totalité du buffer doit être une tranche physique contiguë
de la section candidate. Le lookup normal du buffer ouvre cette section
via D3D12 OpenExistingHeapFromFileMapping et place un buffer partagé
ALLOW_UNORDERED_ACCESS. La traduction D3D12 utilise son adresse native
et le décalage physique. Le CPU conserve ses pointeurs originaux.
Aucun autre pool n'est admis par le commutateur NRMB. Le chemin partagé
existant conserve les tickets de mapping, le suivi des écritures GPU et
les fences; les demandes de refresh qui ne sont plus des copies sont
supprimées. Le scan des descripteurs du ring reste pour le moment en place.

Ce mode est expérimental, spécifique au layout identifié, sans modification
du backend D3D12 ni des shaders. Un layout non conforme, une section
discontinue ou un refus du pilote conserve le chemin historique. Les
gardes des bindings physiques sont activées après validation du layout;
cela peut désactiver certaines optimisations incompatibles. Le pilote
hybride de phase 1 n'est pas requis pour le test de phase 2.

```cmd
set "VICTORY_NRMB_DESCRIPTORS=check"
set "VICTORY_NRMB_RING=1"
set "VICTORY_VUM_PHYSICAL=0"
set "VICTORY_FG=0"
```

Utiliser le prologue habituel. La ligne `NRMB ring native shared D3D12
backing active` et les colonnes `nrmb_ring_*` distinguent une réservation
candidate, un layout validé et un vrai binding D3D12. Si les octets natifs
restent à zéro, aucun gain du ring n'est attendu. Les octets de refresh
omis sont des demandes logiques, pas nécessairement des octets PCIe
économisés. Comparer les lignes de trafic du buffer, les copies CPU,
les frametimes et le rendu. La résidence en RAM peut également coûter
de la bande passante GPU; ce test décide si le backing partagé est une
bonne solution avant de séparer les constantes des zones GPU-write.

## Build 182 — admission du ring par provenance RAGE

Le build 181 a produit des compteurs ring nuls. Le script de lancement
est correct; faute du journal de cette session la condition précise de
refus n'est pas établie. La réservation et les pages ne sont plus
sélectionnées par leur ordre supposé ni par le seul thread de démarrage.

Dans le renderer retail validé, le runtime identifie les appels XMem
issus de la fonction 0x1E86440 grâce à son entrée d'unwind Windows. Il
accepte aussi l'adresse de retour du call 0x2478E22 seulement si le
code contient effectivement un CALL direct vers 0x5C5FF00. Un appel
sans cette provenance ne reçoit jamais de backing NRMB. Les pages
physiques peuvent être demandées avant la réservation: dans ce cas la
section est bornée à 256 Mio; si la réservation est déjà connue, sa
taille sert de borne. Aucune autre allocation n'est sélectionnée.
La validation finale vérifie toujours le layout et la contiguïté
physique de la totalité du buffer et son appartenance à la section
candidate. La section peut être plus grande que la réservation.

Les huit colonnes supplémentaires `nrmb_ring_init_*`,
`nrmb_ring_origin_unavailable`, `nrmb_ring_reservation_*`,
`nrmb_ring_physical_calls_*` et `nrmb_ring_selected_physical_pages`
permettent de distinguer: hook exécuté, provenance indisponible,
réservation reconnue, appels physiques reconnus, pages admises, fin
d'initialisation. Si l'unwind Windows ne remonte pas aux sites RAGE
documentés, le pilote refuse prudemment le chemin natif. Aucun paramètre
de lancement ne change.

## Build 183 — admission complète du ring et première Home Table

Le journal du build 182 identifie un appel de 2 960 pages physiques (185 Mio),
mais aucune réservation virtuelle reconnue. Le backing natif reste nul.
Les réservations de placeholders réussies à adresse imposée passent désormais
par le même contrôle de provenance que les réservations à adresse choisie.
Si la réservation est connue avant l'allocation physique, sa taille borne la
section. Si elle reste inconnue, la section garde la borne de 256 Mio; elle ne
peut pas être redimensionnée sans déplacer les pages déjà attribuées.

En absence de réservation observée, la taille proposée est celle des pages
physiques admises par provenance; les globals RAGE donnent le début. Ce chemin
n'est accepté que si la totalité de cette plage, des descripteurs aux régions
auxiliaires, correspond à un mapping physique contigu de la section candidate,
commise, depuis l'offset zéro. Les contrôles existants de layout et de génération
restent obligatoires. Une réservation ambiguë demeure un refus.

La phase 3 commence dans `crates/victory-gpu/src/nrmb_home.rs`. La Home Table
associe une génération de section et un intervalle physique à un seul backing
natif et à sa classe (RAM partagée pour le ring). Les adresses virtuelles passent
par le mapping XMem/inplace déjà existant, de sorte que les alias convergent
vers la même entrée. Les recouvrements et les accès hors de l'intervalle sont
refusés. Le ring est son premier consommateur réel: le pool historique garde
ses métadonnées d'admission mais ne conserve plus un second propriétaire du
backing du ring. La disparition d'une génération retire les homes derrière
les fences via la retraite existante. Les autres allocations restent sur VUM.
Les tests unitaires couvrent la résolution, les offsets, le refus des conflits
et la retraite par génération. Ce n'est pas encore le placement global RAGE,
ni une migration VRAM/RAM, ni Release on Send.

Paramètres inchangés. Vérifier les lignes `NRMB ring reservation verified` ou
`NRMB ring reservation missing: checking complete physical mapping`, puis
`NRMB ring physical layout validated` et enfin `NRMB ring native shared D3D12
backing active (One Home)`. Les colonnes `nrmb_ring_native_bytes` et
`nrmb_ring_native_binds_cumulative` doivent être non nulles; les refreshs omis
restent des requêtes logiques. Vérifier le rendu et comparer les frametimes.

## Build 184 — validation ciblée et deuxième consommateur One Home

Le build 183 sélectionne 2 960 pages mais refuse la preuve intégrale du
mapping de 185 Mio. Le log montre une réservation effective Windows de type
`0x42000` (MEM_RESERVE | MEM_RESERVE_PLACEHOLDER). L'admission vérifie
maintenant les bits effectifs du host, indépendamment de l'encodage Xbox.
La preuve physique porte sur la ressource de 174 Mio réellement consommée
(constantes et régions auxiliaires), et non sur son préfixe de descripteurs.
La provenance, les limites, la contiguïté, la section/génération et l'étendue
des pages effectivement admises restent impératives. Le refus distingue
maintenant l'absence de vue, les trous et la dispersion physique et affiche
les identités de la première et de la dernière page.

La Home Table devient aussi propriétaire des backings natifs dédiés XMem
(ancien chemin VUM1). Le registre VA ne conserve que les métadonnées de
cycle de vie et l'identité physique; la résolution D3D12 utilise la Home
Table, et la destruction de section retire le backing derrière les fences
existantes. Ce chemin est indépendant de la réussite du ring. Les classes
`RageRing` et `XmemShared` distinguent les deux provenances actuellement
prouvées; ce n'est pas encore une classification exhaustive des pools RAGE.
Le budget, les attributs XMem, les gardes et les règles de copie des autres
allocations ne changent pas. Les allocations dédiées étaient déjà sans copie
miroir: cette migration structurelle ne promet donc pas un gain de FPS.
Le placement VRAM et la transition de propriété restent à implémenter.

Nouveaux compteurs: `nrmb_home_ring_count`, `nrmb_home_ring_bytes`,
`nrmb_home_xmem_count`, `nrmb_home_xmem_bytes`,
`nrmb_home_xmem_resolves_cumulative`, `nrmb_home_xmem_misses_cumulative`.
La migration XMem doit montrer des homes et des résolutions réels, même si
le ring retombe sur VUM. Vérifier les logs avec les mêmes paramètres.

## Build 185 — permutation à la source, classe GPU locale

Le build 184 a prouvé la réservation exacte (185 Mio) et une section
commise unique, mais le mapping virtuel des 174 Mio est dispersé. Les
numéros de pages Xbox ne sont pas modifiés: les appels de mapping du pool
vérifié permutent les offsets de deux pages **jamais exposées**, avant
MapViewOfFile3. Les recherches qui sortent un Slice de PAGES (y compris
DirectStorage et ses vues privées) figent son offset. Le verrou PAGES
exclut toute recherche concurrente durant une permutation; les alias et
les pages déjà exposées gardent leur identité. L'admission finale exige
toujours la preuve complète de contiguïté. Les deux nouveaux compteurs
initial_reordered_pages / initial_blocked_pages précisent le résultat.

La classe GpuLocal est intégrée à la Home Table via un index physique
local typé. Une réservation porte une référence au Shadow D3D12 existant
et un fence de production unique. Les pages sont admises après protection
de tous les alias par le moteur résident existant; les soumissions mettent
à jour le fence canonique, le readback utilise la ressource et l'offset de
ce home, et la publication RAM retire le home après la copie et la
restauration des protections. Une réservation non soumise peut être
révoquée sans readback. Aucune nouvelle copie GPU n'est créée. La RAM reste
allouée (release-on-send ultérieur). Les six compteurs nrmb_home_vram_*
mesurent réservations, octets autoritaires, admissions, soumissions,
restaurations et révocations.

Deux tests séparés: conserver les paramètres du build 184 pour le ring;
pour le pilote VRAM, VICTORY_NRMB_RING=0, VICTORY_NRMB_VRAM=1 et
VICTORY_VUM_PHYSICAL=0, avec le niveau inplace existant à 0. La contrainte
de compatibilité historique du moteur résident est conservée; combiner
les deux modes reste à valider avant de la retirer. Le pilote VRAM
réutilise le mécanisme de protection/restauration existant; il ne constitue
pas encore un placement RAGE exhaustif ni une suppression des miroirs.

## Build 187 — séparation du ring stable et des remaps VUM

Le build 186 a activé le backing partagé du ring, mais aussi le mode
historique de validation des mappings. Le build 187 donne au ring une
preuve de mapping canonique (section, génération, plage et offset) et
un epoch indépendant. Tant que l'epoch vaut 1, et que le VUM physique
générique est inactif, les parcours complets des tickets des listes et
heaps sont évités. La validation finale conserve le verrou de lecture
MAPPING jusqu'à ExecuteCommandLists. Toute modification des vues du
ring ou de sa section invalide définitivement la preuve pour ce run;
les vérifications exactes et rebinding historiques reprennent alors.
Les tickets continuent d'être enregistrés pour ce fallback.

En mode ring seul, les admissions natives sont limitées à la plage
canonique et à son offset prouvé. Les alias hors de cette plage gardent
la voie de copie compatible; les dépendances physiques et notifications
aux alias sont conservées. Les attentes de lecture dues au backing
partagé sont limitées aux octets physiques de ce home, au lieu de toute
mémoire mappée. Le pipeline parallèle des descripteurs est rétabli
tant que la preuve est stable; les caches de tables incompatibles avec
le suivi des tickets restent désactivés.

Nouveaux compteurs: nrmb_ring_mapping_epoch (1 = preuve initiale intacte),
nrmb_ring_fast_recording_passes_cumulative, nrmb_ring_fast_heap_passes_cumulative,
nrmb_ring_fast_sends_cumulative. Comparer les contrôles de tickets/frame,
les temps d'envoi et de gestion des heaps, et le frametime sur le même
prologue. Le pilote GpuLocal reste indépendant: pas de changement de
placement VRAM ni de release-on-send dans ce build.

## Build 188 — consommateurs natifs du ring et coexistence GpuLocal

La déclaration UAV de 174 Mio n'est pas réductible à partir des seules
bornes RAGE: les passes de skinning adressent le heap via des records
GPU. Les bornes constantes/auxiliaires sont maintenant conservées pour
classifier les consommateurs, **pas** pour tronquer une écriture. Lorsque
la section initiale est contiguë et chaque octet du ring n'a que son VA
canonique, le planificateur peut lire ce backing partagé par une copie
GPU ordonnée après les producteurs précédents. Les fills et copies dont
la destination est compatible utilisent le snapshot de la prelude, avec
barrières et durée de vie existantes. Aucun accès CPU n'est ignoré par
heuristique; les écritures vers le ring, les copies placées conflictuelles
et les sources étrangères ou sans producteur identifié restent refusées.
Un alias supplémentaire désactive définitivement ce routage; le guard de
soumission vérifie encore la preuve avant ExecuteCommandLists. Le CSV
expose le statut de la preuve, les lectures de constantes/auxiliaires,
les octets de snapshot et les copies issues du ring.

VICTORY_NRMB_VRAM=1 peut désormais coexister avec VICTORY_NRMB_RING=1,
avec VICTORY_VUM_PHYSICAL=0 et VICTORY_INPLACE=0. L'ancien mode résident
conserve son test de compatibilité. Les admissions GpuLocal exigent
encore SEC_RESERVE, la protection de tous les alias et un backing local;
la Home Table refuse explicitement les recouvrements avec un home RAM
partagé. Le planificateur de consommateurs résidents utilise directement
la référence canonique LocalHome. La préparation des admissions précède
le guard final de soumission pour éviter la prise imbriquée du verrou
MAPPING. Ce pilote ne libère pas encore la RAM ni ne change les critères
de placement des ressources non admises. Tester d'abord le ring seul,
puis le mode combiné NRMB_VRAM=1, avec les mêmes paramètres de référence.

## Build 189 — NRMB ownership across submissions and initial placement

The build 188 pilot restored pages for the generic submission fallback,
even if the submission did not use those pages. In NRMB mode the supported
late/relay path now separates declared writers with actual CardRange
coverage from eager writers and resolves only the latter's ranges (plus
explicit CPU publications), across every registered alias. A synchronous
submission scopes its GPU-write preflight to those ranges; opaque steps
and unsupported relay/diagnostic modes still drain conservatively.
The producer coverage sent to the relay is limited to the supported
native writes. Picked writers discovered later receive targeted preflight;
unknown observations cannot prove ownership.

LocalHome is the sole resident native owner reference; Page retains a
separate Shadow reference only for the snapshot mode. At resource
registration NRMB classifies the existing descriptor-derived heap/usage
intent. Complete aligned GPU-writable buffer candidates choose the local
allocation before compatibility staging on their first binding. Their
first declared producer may reserve full pages before sending, without
requiring a prior eager readback. The seed is bounded and rotates through
the declared extent. All existing physical-run, SEC_RESERVE, alias,
active-access, earlier-writer, CPU-consumer, mirror and guard checks
remain mandatory. Flags do not establish exclusive GPU ownership.

The policy CSV distinguishes registered candidates, actual local bytes
allocated, initial producer admissions, and scoped fallback publications
and retention events (events, not unique pages). This is not yet a full
RAGE allocation-class decoder or Release on Send: compatibility staging
and physical RAM are retained.

## Build 190 — page identity and canonical binding directory

NRMB classifies each complete 64 KiB physical page independently, even
inside a scattered logical GPU buffer. Physical identity and all guest
aliases are resolved in a single registry read and cached (including
structural refusals) per mapping epoch. Section creation/destruction and
view insertion/removal invalidate the cache; mutable CPU access, mirror
versions, producer fences and guard checks remain live. A bounded weak
binding directory indexes existing local resources by generation/physical
offset. The active LocalHome takes precedence; a new registered alias
may reuse a native buffer only after a complete offset-by-offset proof,
including padding, and proof the owner still exists in the resource map.
This prevents additional allocations for eligible aliases of an existing
buffer, including matching scattered layouts, but not arbitrary partial
overlaps of distinct buffers. Existing duplicates are not silently rebound.

VICTORY_NRMB_ALIASES=1 enables this experimental binding route with the
ring and NRMB_VRAM. It retains the previous alias pilot's fail-stop if a
live admitted alias is remapped, and disables the virtual-only ring copy
planner when aliases are live. Default is off until dynamic descriptor
rebinding and retirement are implemented. Use VICTORY_NRMB_ALIASES=0
for the cache-only baseline. SEC_COMMIT and missing full physical pages
remain ineligible for guarded VRAM ownership; CSV distinguishes those
structural reasons from alias refusals and cached hits. The write-watch
precollection omits fully GPU-authoritative intervals, with the actual
refresh still rechecking ownership after any CPU publication. No RAM
allocation is released by this build.

## Build 191 — local mapping proofs and native reserved VRAM allocator

NRMB page proof stamps now combine a section lifetime epoch and a hashed
2 MiB virtual bucket epoch. View insertion/removal invalidates the changed
range and all existing physical aliases. Bucket collisions conservatively
invalidate extra proofs, not valid ownership. Section lifetime changes
still invalidate all cached proofs. Foreign alias submission dependencies
compare section/generation/physical intervals without projecting writers
into every guest VA; other flight paths still use the legacy projection.

VICTORY_NRMB_TILES=1 enables the native reserved-buffer allocator for
GPU-writable title buffers from 1 to 256 MiB. It uses D3D12 reserved
resources, 64 KiB tiles, shared DEFAULT heaps of at least 8 MiB, and
queue-ordered initial mappings completed before descriptor publication.
The physical heap budget (including unused tail) is VICTORY_NRMB_TILES_MB
(default 256, range 32–1024). Tile allocation is append-only within a
live slab; the resource's private COM lifetime owner pins the slab,
including descriptors and in-flight resource references. Empty slabs
are returned to the driver; previously used tiles in nonempty slabs are
not reused until a fence-ordered aliasing/remapping implementation exists.
Unsupported adapters or exhausted budget use the ordinary local buffer.
The existing canonical binding directory handles fully matching aliases;
this is not yet a physical-page tile aliasing allocator for partial overlaps.
All tiles are initially mapped, CPU staging still exists, and no guest RAM
is decommitted. No claim of Release on Send yet. Ten CSV counters distinguish
logical tiled bytes from actual heap charges and shared slab allocations.

## Build 192 — tile extent recycling and physical home identity

The reserved-buffer allocator now owns individual tile extents. A final
COM lease transfers mapped extents into a quarantine tagged with the
host submission/queued serial. Reclamation uses the existing completed
submission boundary; it never waits from a destructor. Free intervals
merge, split and satisfy subsequent allocation requests, including
fragmented ranges across multiple heaps. Empty heaps are released when
no live or quarantined extent pins them. The initial mapping queue is a
private DIRECT queue; if a reused interval occurs, it executes a global
aliasing barrier after mapping and waits for its fence before publishing
the new resource. Failed allocations before any mapping return their
ranges without waiting. Existing queue/descriptor lifetime assumptions
still apply; verify actual recycling and D3D12 correctness in game.

Each NRMB reserved resource has an immutable native tile layout keyed by
COM identity; LocalHome resolves (Xbox section generation, offset) to
that precise heap/tile coordinate. A reverse index rejects conflicting
writable physical owners. This supplies the identity boundary for future
partial alias remapping, but does not permit simultaneous distinct D3D12
resources to access the same physical tile. Existing alias binding remains
limited to views fully contained in a proven canonical resource.

All exposed tiles are mapped before the resource is first bound. Sparse
live mapping/unmapping requires proven shader bounds, including bindless
and unsized root accesses; an unproved bound cannot be treated as unused.

Release on Send preparation: SEC_RESERVE committed pages cannot be
individually decommitted with VirtualFree (Microsoft CreateFileMapping
documentation). VICTORY_NRMB_RAM_SEGMENTS_MB (default 0, experimental
8–128) optionally splits ordinary physical allocations into independently
owned sections; page IDs, alias mapping and DirectStorage use existing
slice machinery. This is a preparatory source-allocation path, not
Release on Send. It can affect mapping overhead and should be tested
separately. Actual early RAM release requires a stable Xbox page identity
independent of Windows section lifetime, replacing all CPU views with
faultable placeholders and restoring exact contents on CPU access.
Never report PAGE_NOACCESS or a tile lease as freed RAM.

## Build 193 — bounded Release on Send pilot

VICTORY_NRMB_RELEASE_ON_SEND=1 enables independently owned 64 KiB RAM
sections, up to VICTORY_NRMB_RELEASE_MIB (default 16, maximum 64) and up
to 64 pages per physical allocation. The verified native ring and imported
pools are excluded. Xbox page numbers, Section Arc and GPU section
generation remain stable; managed section identity is a monotonic token
rather than an OS handle. All mapping and DirectStorage access resolves
that token under the existing mapping/physical CPU lease. No persistent
HLE window is allowed for these sections.

At the existing settled host sweep, under a try-only exclusive mapping
lease and demand STATE, only completed GPU-authoritative pages with a
single exact protected guest view and no active CPU lease can release.
The original guest view is replaced with its inaccessible placeholder,
the hidden view unmapped and the actual pagefile section handle closed.
The commit audit is decremented only after all three succeed. The logical
mapping/guard census and native GPU VA are unchanged. Fault or explicit
CPU/compatibility publication reads back the authoritative GPU page,
creates a fresh section and hidden view, fills it and the staging page,
then publishes the complete guest page read-only at the same address.
Subsequent HLE access uses the new handle. The existing watch handler
handles writes. Other resident pages retain their original publication
path. Failed unmap before mutation refuses release; failures after
mutation fail-stop rather than exposing stale data.

This is deliberately limited to single-view 64 KiB sections and a
bounded prefix; arbitrary multi-view backing replacement and stable
identity of all physical allocations are not implemented. The section
backing is actually destroyed, but historical D3D12 staging remains
allocated. The eight CSV counters distinguish released/returned pages,
currently released bytes and refusals. The feature is off by default;
validate actual nonzero release and restoration in game before expanding.

Before selecting any independent section, the backend probes an actual
placeholder map, protect, unmap, close, recreate, read-only remap and
VirtualProtect back to writable, on disposable host memory. If the driver
or OS refuses the latter transition or any earlier step, release-on-send
is disabled (nrmb_ram_release_probe=2) rather than publishing an
unwritable guest view. Probe=1 means the primitive works, not that title
pages have been released. Probe=0 means not yet attempted.

## Build 194 — compatible restoration rights and exact VM diagnostics

The new section is filled before the guest view is made visible. Restore
maps with PAGE_READWRITE, then immediately downgrades to PAGE_READONLY
using VirtualProtect. This preserves maximum mapping access for later
CPU write faults. Raw CPU stores can bypass the demand lock during the
short writable interval: no bytes are overwritten after mapping, and
the entire restored page is conservatively flagged through the existing
BESIDE/PUBLISHED write-watch protocol after protection. The existing
GUARDS state is retained; the callback does not acquire GUARDS under
STATE. This avoids silently assuming that a restored page stayed clean.
The next refresh can reupload it; that conservative cost is intentional.

The startup probe now exercises initial placeholder mapping and guest
commit, hidden alias mapping, release with the alias still live, close,
new section creation, hidden commit/fill, read-write remapping, read-only
protection, reopening for writes, and final release. It verifies all
64 KiB before and after reopening. Failure logs exact stage, operation
and Win32 code before cleanup; invariant failures use code zero. CSV
adds nrmb_ram_probe_failed_stage, nrmb_ram_probe_win32_error and
nrmb_ram_restore_dirty_pages_cumulative. Runtime mapping/unmapping
failures also identify the operation and OS error. No safety probe is
bypassed and the original budget and launch options are unchanged.

## Build 195 — resource-directed first-map RAM backing and adaptive tiles

Build 194 passed the Windows probe but registered 192 independent backings
at startup and released none. Stop choosing a prefix of each physical
allocation. Ordinary SEC_RESERVE slices now track their first exposure
(including DirectStorage). A registered GPU-writable descriptor with a
complete guest page adds its range to the source-selection directory.
When XMem first maps an untouched, uncommitted physical page into a
selected range, it can replace that page's backing with an independent
64 KiB section before the Slice escapes PAGES. The opaque Xbox page ID
does not change. Previously exposed/committed pages and shared/imported
pools are explicitly excluded; no existing data is discarded. The
resource directory is updated on registration/unregistration and is
independent of the shadow map. Optional comma-separated hexadecimal
start+length hints in VICTORY_NRMB_RELEASE_RANGES can bootstrap earlier
mappings where resource registration has not yet occurred. These are
allocation-shape hints only: all GPU ownership, CPU guard, single-view,
producer, completion and release checks from build 194 remain mandatory.

For the build 194 reference scene, the observed GPU-local candidates
include 0xac6160000+0x3200000, 0xaf5b70000+0x1800000,
0xaf4e70000+0xc00000 and 0xac9360000+0x1900000. These guest ranges are
session-derived hints, not a proven static RAGE pool ABI. To bootstrap
the pilot on this title, use:
```cmd
set "VICTORY_NRMB_RELEASE_RANGES=ac6160000+3200000,af5b70000+1800000,af4e70000+c00000,ac9360000+1900000"
set "VICTORY_NRMB_TILES_MB=auto"
```
An earlier mapping at a different guest address or a DirectStorage
lookup freezes the page, so this is not yet a general migration of
already exposed physical sections. The source counters distinguish
matches, successful splits, previous exposure/structural refusals and
allocation refusals. Verify real released bytes and restored pages.

Placement now admits GPU-writable buffers with full interior guest
pages, rather than requiring the entire buffer base to be 64 KiB
aligned. Explicit CPU upload/readback buffers remain system-backed in
NRMB mode unless CARD_ALL was expressly requested. This is still
descriptor-derived intent, not exhaustive RAGE class decoding. The
tile allocator's automatic cap is one eighth of current local DXGI
budget (128–1024 MiB), additionally constrained by available headroom
after reserving at least 512 MiB or 10% of budget. A numeric override
retains a bounded cap and the same headroom check. Existing live tiles
are never evicted by this policy. The CSV records the last effective
budget. Unsupported or exhausted paths retain the previous fallback;
all tiles are still mapped before shader use, and staging remains.

## Build 196 — independent NRMB ownership and release scheduling

Build 195 reached 64 MiB of authoritative resident pages while 428 MiB
was already mapped in native tiles. NRMB now uses its own live capacity:
VICTORY_NRMB_RESIDENT_MIB (default 512, range 4–1024 MiB), bounded by
the actual local title-buffer bytes, not a second VRAM allocation.
The legacy VUM_RESIDENT_MIB applies only to the legacy path. New-admission
work is skipped when the ownership cap is full, AFTER the mandatory
foreign-dependency preflight. Existing owners are unaffected.

Release-on-send now separates preparation capacity from release capacity:
VICTORY_NRMB_RELEASE_SOURCE_MIB (default 128, range 16–256 MiB)
bounds independent 64 KiB sections; VICTORY_NRMB_RELEASE_MIB continues
to bound the actual currently released bytes (16 MiB default, 64 maximum).
A real resident admission records the exact managed backing identity only
for a single-view independent section. At completed-fence sweeps, only
these admissions are considered for release, with oldest completed
producer first and all existing identity, lease, protection and OS checks
retained. A release quota is charged only on successful destruction of
the RAM backing and is returned on restoration. Separate audit counters
identify the overlap between prepared sections and resident admissions,
fence waits, exclusive mapping lock contention, CPU leases, identity
mismatches and final release refusals. The source preparation cap is still
finite, and previously exposed multi-page sections cannot be split safely
by this implementation. The historical staging allocation remains.

For the next benchmark retain the build 195 launch options, replacing
VICTORY_NRMB_DESCRIPTORS=check by VICTORY_NRMB_DESCRIPTORS=hybrid.
Hybrid is still experimental and explicit. Each qualified main-heap page
has an independent full-audit deadline (30 frames from its last full
scan), rather than synchronizing every audit. No changes to qualification,
missed-writer rejection, pending notifications or legacy fallback.
Neither per-page qualification nor periodic audit proves absence of future
unintercepted writes; visual correctness must be tested. The existing
adaptive tiles budget is unchanged.

```cmd
set "VICTORY_NRMB_RESIDENT_MIB=512"
set "VICTORY_NRMB_RELEASE_SOURCE_MIB=128"
set "VICTORY_NRMB_DESCRIPTORS=hybrid"
```

## Build 197 — targeted private graphics-pool source migration

The build 196 log identifies 0x960710000 (45 MiB) and 0x963410000
(5.15 MiB) as high-readback allocations with failed physical proofs.
They lie within the initial private 0x948a00000+0x4fd00000 XMem graphics
pool (logged protection 0x2404, flags 0x283, host kind 0x203000).
This is a source-allocation hypothesis, not proof of actual GPU use.

Enable the opt-in pilot with VICTORY_NRMB_PRIVATE_POOL=1. The HLE selects
only the exact host-chosen, fully committed XMem call above, on native
Windows with release-on-send support. It reserves a contiguous guest VA
range using the original address requirements, then replaces placeholders
with SEC_RESERVE sections and commits them before returning the address.
The costly interval is selected RELATIVE to the returned pool base:
0x17d10000..0x1af40000 (803 independent 64 KiB pages, 50.1875 MiB).
Other bytes in that allocation use two contiguous section views. All
sections are registered with normal NRMB generation and view tracking.
If a single-page managed-section quota is unavailable, that page still
gets a real nonreleasable section identity. Allocation setup is
transactional; failure rolls back every view and placeholder before
the original allocation path is used. Full release restores outstanding
GPU owners and then destroys the mappings/section handles.

The original logical RW allocation is exposed through HLE VirtualQuery,
VirtualQueryEx and XMemVirtualQuery; recommitting already committed RW
pages or requesting RW protection is a logical no-op (not a bypass of
NRMB page guards). Non-RW protection changes, partial free/decommit and
extended commit parameters for the pilot are not implemented and
explicitly fail with ERROR_NOT_SUPPORTED. Only the known committed pool
is selected. External calls bypassing the wrapped imports are not covered.
This changes the host mapping representation and loses private
GetWriteWatch for this pool, so it is experimental, not a universal
replacement of the private allocator. Arbitrary live MEM_PRIVATE
allocations cannot safely be given a hidden section alias simply by
inventing an identity. Arbitrary already exposed multi-page sections
still cannot be destroyed at page granularity.

Known foreign-dependency publications now cause only a same-frame NRMB
admission throttle. Real CPU faults, opaque dependencies and the legacy
path keep existing hot/cooldown policy. All active leases, alias checks,
producer ordering, guard and fence checks remain in force. The
qualification of descriptor pages and adaptive tile allocator are
unchanged. The remaining VUM staging allocation is not removed.

Expected diagnostic: "NRMB private graphics pool active; canonical section identities"
with the actual base, target addresses, view count and managed count.
Then examine per-buffer physical refusals, managed resident admissions,
released/restored pages, CPU-busy/fence/identity refusals, readbacks and
frame percentiles. Successful setup alone proves no performance gain.

```cmd
set "VICTORY_NRMB_PRIVATE_POOL=1"
```

## Build 198 — native foreign-home transfer (phase 5 first route)

Build 197 revealed repeated foreign-home publications, primarily between
physical aliases of distinct D3D12 buffers. The same-frame retry policy
caused frequent readback/re-admission. Opt in with
VICTORY_NRMB_NATIVE_HANDOFF=1.

The first submission preflight now records the actual consumer Shadow.
A page may stay GPU-authoritative across a change of native buffer only
when every known request for the entire submission identifies exactly
one destination owner and virtual page coordinate, with no explicit
RAM or opaque dependency, no prior eager flight touching any alias,
no active CPU lease, and exact matching physical generation/offset.
Both source and destination must be real local buffers with full pages.
The destination must have no outstanding CPU upload; released pages,
ambiguous aliases, a conflicting native tile and batches with overlapping
source/destination native resources fall back. The separate native
copy/fill prelude is not combined with this pilot.

Under the existing mapping lease and demand STATE lock, copy up to 64
pages directly on the ordered direct GPU queue, using one fence wait
for the batch. No CPU readback/staging copy, no new RAM protection or
Home admission, no change to the physical identity or the guarded alias
set. After completion, replace the LocalHome owner, tile reverse index,
primary VA and publication mirror; invalidate old and new staging CPU
version stamps conservatively. Subsequent refresh and writer preparation
see the new owner. Real CPU access and unsupported consumers still
materialize normally. Native transfer errors use the existing fail-stop
policy, not a stale fallback.

A successful handoff has no cooldown because it never publishes to RAM.
For genuinely unresolved foreign routes restore the previous bounded
foreign backoff (default 120 frames with foreign policy active) to avoid
the build 197 one-frame churn. This is not a universal alias implementation:
simultaneous consumers of different native buffers within one submission
still require the old route. The transfer performs a synchronous GPU wait,
which may itself limit gains. Staging allocations are still needed for
unmigrated pages and real CPU publication; this build bypasses staging
for proven GPU-to-GPU transfers, not globally.

CSV counts candidates, batches, transferred pages/bytes, competing or
CPU consumers, busy/earlier/baseline refusals, batch conflicts, and fence
wait ns. Compare these with publication origins, actual readbacks, uploads,
GPU occupancy and the stationary benchmark. No performance guarantee.

```cmd
set "VICTORY_NRMB_NATIVE_HANDOFF=1"
```

## Build 199 — partition the legacy merge; distinguish internal RAM use

Build 198's 45 MiB buffer 0x960710000 still reported 278.2 hot refusals
per frame and CPU publications without VEH faults. Inspection shows
that the historical merge_under_writes path protects/reads its entire
busy interval whenever only PART of it is under exact native authority.
This forces same-home pages back to RAM. It also labels the compatibility
layer's explicit refresh lease as title CPU demand.

Under NRMB, stale_under_writes and merge_under_writes now partition their
joined busy intervals against the live Home Table before acquiring the
CPU journal locks or asking for RAM. Only submitted resident pages of
the exact same Shadow and primary VA are excluded; foreign homes,
unsubmitted reservations and uncovered gaps remain on the old path.
The submission lock prevents another producer admitting new pages here;
actual reads of gaps still take the existing CPU leases. No new CPU
access permissions are granted to guarded aliases.

The explicit Shadow refresh/merge access leases now record
InternalRefresh rather than Cpu when NRMB is active. Actual copies that
require RAM still materialize and retain the standard forced cooldown
(8 frames); they no longer set the 120-frame real CPU hot history.
Unknown/general HLE CPU accesses, physical I/O and VEH faults keep their
existing policy. Foreign-home fallback retains build 198's longer
cooldown. This does not assume all non-VEH accesses are artificial.

With the existing alias pilot, a newly registered, fully covered aligned
same-VA slice can reuse a live tile-backed canonical buffer. Its padded
range must fit the owner's logical range, all native tiles must exist,
and the existing complete physical generation/offset proof and lifetime
checks must pass. The logical view retains its own bounds and routes all
GPU operations through the same resource and coherence journal; no
duplicate D3D12 resource, allocation or tile mapping is created for the
slice. Existing cross-VA full-range aliases remain unchanged. The
existing alias remap fail-stop and view budgets still apply. Partially
overlapping distinct native resources, existing live descriptors and
arbitrary simultaneous aliasing of D3D12 reserved resources are not
converted: these need an allocator and ordering model covering both
resources, not an unsafe UpdateTileMappings substitution.

Seven CSV counters separate internal publications/readback bytes, merge
partition queries/excluded logical bytes/mixed ranges, and newly reused
canonical tile views/logical bytes. Logical bytes excluded are not
measured PCIe savings. No new launch switches; keep build 198 settings.
The staging allocation remains for real CPU publication and nonmigrated
resources. Compare hot refusals, internal vs CPU publications, readbacks,
admissions, and actual frame percentiles.

## Build 200 — native submission refresh projection and producer index

After build 199, most historical refresh calls copied no bytes, despite
the successful reduction in readback traffic. Under NRMB, an exact
live submitted LocalHome now partitions each refresh decision before
checking the historical CPU journal: a fully native range is current,
and mixed ranges need version proof only for their RAM gaps. Any foreign
home, alias coordinate mismatch or unsubmitted reservation falls back.
The ordinary refresh path still checks live ownership before copying.

At legacy front/ahead/final flush boundaries, remove fully covered native
refresh jobs before worker dispatch, under one STATE acquisition per batch.
This skips the CPU journal and staging refresh for those jobs. Keep all
write declarations, GPU fences and resource lifetime records. Mixed
requests not proved current continue through the existing safe update
path. No ownership cache persists across publication or remapping.
The producer path now merges declarations by native owner and searches
their disjoint intervals instead of scanning the full declared set for
every resident page. The old path remains for non-NRMB mode.

Seven CSV counters report native refresh proofs, logical owned bytes,
fully native and clean mixed queries, omitted jobs and logical bytes,
and indexed producer intervals. These logical byte counts are not PCIe
savings. The new job filter is conservative but still costs a STATE scan;
benchmark the actual CPU time rather than infer a gain from counts.

Release-on-send default quota raised from 16 to 64 MiB (existing hard
cap). Explicit environment overrides still win. For the existing launch
script replace VICTORY_NRMB_RELEASE_MIB=16 with 64. The prepared-source
budget remains unchanged. No new option required.

Physical staging allocation removal is NOT implemented here: the
current Shadow stores raw mapped staging addresses in Page::mirror and
uses the staging reference for admission, partial writes and real CPU
publication. Removing those allocations without replacing that
contract would violate coherence. The native refresh route bypasses
staging operations for proved ranges; it does not free the allocation.
Windows compilation and gameplay validation remain necessary.

## Build 201 — recorded native read dependencies

The canonical resource resolution used by descriptor/root buffer access and asynchronous heap refresh insertion now emits NativeRead instead of Refresh for a fully covered, submitted exact resident home. Recording uses a try-only STATE proof and retains the original resource, interval and per-Shadow ownership generation. Publication to RAM (including mapping changes), resident admission and native handoff invalidate affected generations before changing ownership. The exact native resource is retained by Arc until list reset. A changed generation is rechecked against live authority; a failed check falls back to the original refresh at the original step. No resource address in a closed list is rewritten. NativeRead remains visible to preflight, alias hazards, diagnostics, write-watch coverage, flight reconciliation, and copy placement. At front/ahead planning it does not generate a refresh touch if its proof holds; at execution the proof is rechecked and a valid native read bypasses Batch.add and worker scheduling. GPU writes retain their ordinary declarations and fences. No grant of CPU access and no staging allocation removal. Dynamic or unproven ranges, including mixed spans, use the existing paths. Seven new cumulative counters distinguish recorded reads, logical bytes, generation hits, reproofs, execution skips/fallbacks and busy recording fallbacks. This is a conservative upstream native route for the migrated subset, not a replacement of every RAGE descriptor lookup or the entire VUM. VICTORY_NRMB_NATIVE_READ=0 disables this pilot, on by default under NRMB. Keep build 200 launch configuration. Windows compilation and validation required.

## Build 202 — mixed native reads and initial backing allocation

Build 201 proved stable exact-range native read dependencies but only
admitted fully native intervals. Build 202 records a positive native
ownership proof even when the range has RAM gaps. Retain the original
GPU access interval for preflight, hazard analysis, card placement and
front/ahead planning. At the original execution point, if the owner
generation is unchanged, only the saved RAM gaps are added to Batch.
The existing batch may coalesce them and performs its usual live
refresh checks. If generation changes, fall back to the full interval
or reprove a fully native read. No CPU journal result is cached. The
positive recording proof is bounded to 16 gaps and a 256-entry
thread-local cache keyed by immutable Shadow id, exact range and
generation. A cache hit needs no STATE lock. Unproven, foreign,
unsubmitted and busy cases retain the ordinary refresh.

The initial-allocation pilot (VICTORY_NRMB_EARLY_ALLOC=1) moves backing
selection from first descriptor lookup to resource registration for
aligned GPU-write candidates of 1–128 MiB, with a conservative 128 MiB
cumulative rounded attempt budget. Both paths use exactly the same
registered-entry resolver, including existing alias/shared backing
checks and device memory limits. No GPU authority is granted before
a real producer and the existing coherence/guard admission. This is
classification from D3D12.X heap/usage intent, not an exhaustive RAGE
memory class decoder. The pilot may allocate resources that would
otherwise never be used; explicit opt-in and counters distinguish it.
Mixed reads are enabled by default when NativeRead is enabled;
VICTORY_NRMB_MIXED_READ=0 retains full-only admission.

Permanent staging removal remains unimplemented. Shadow::data,
Home's mapped D3D12 resource, compare/send operations, admission
baseline and Page::mirror restoration still require it. Physical
release cannot be made safe by replacing those pointers with null.
No claim of a GPU-only backing or memory reduction for this build.
Eleven audit counters distinguish mixed reads, cache hits, logical
RAM/GPU bytes and invalidations, and early allocation attempts and
resolved/local backings. Logical bytes are not measured bus traffic.
Windows compilation/gameplay validation required.


## Build 203 — creation provenance (NRMB V2, first implementation lot)

The 2 December executable study identifies RAGE creation 0x193DE10,
allocator dispatch 0x2474690, 0x4FC99C0 and 0x104070, release
0x1086B0, and D3D12.X 0x428 / 0x3F8. The ABI and allocator selector
semantics still require local disassembly/caller verification; this build
does not install guessed hooks. The existing physical HomeTable remains
canonical and is not duplicated.

Set VICTORY_NRMB_PROVENANCE=1 before launching, with the diagnostics
build, to record a unique resource creation identity at the already
implemented device boundaries. Committed creation is observed before
Memory::for_resource; at-address creation is observed after RAGE's
storage allocation. Placed resources are associated with their heap
address. Events include descriptor, heap, footprint, logical address,
object, contiguous physical observation (section, generation, offset,
section extent when known), mapping epoch, HRESULT, object destruction,
and first Map/Unmap/GPUVA observation. A missing physical run is not
proof of no pages; a missing Map is not proof of no CPU access. Resource
IDs are not allocation IDs: alias and generation must still be matched.

Two buffer fetch recording paths identify the source Shadow ID, guest
base, byte interval and copy cause. Snapshot source copies may be
GPU-to-GPU, and recorded commands are not measured PCIe traffic or
proof of completed submission. The tracing is opt-in and potentially
expensive; use only for qualification, not performance benchmarking.
It neither changes memory placement nor removes a mirror. The trace
is not exhaustive (raw CPU accesses, RAGE allocation provenance,
texture copies and other fetch paths remain to be correlated).

Next: locally verify the exact RAGE allocator ABIs and selector/vtable
semantics, tie semantic creation and release to physical allocations,
then choose a proven family and introduce a Resource backing which
can exist without permanent CPU data. Do not equate DEFAULT or UAV with
GPU-only use, nor substitute a scan of already allocated pages.


## Build 205 — creation-bound native GPU resources (NRMB V2)

Build 204 provenance identifies hot Shadow IDs 3765, 59 and 198; their
resource creation IDs are 4602, 4559 and 4479 respectively, not the
Shadow IDs. Their DEFAULT/UAV descriptions and absent Map observations
do not establish GPU-only use. The per-allocation census shows sustained
foreign-ownership cooldown, not merely failed initial placement.

With VICTORY_NRMB_NATIVE_BACKING=1, an at-address DEFAULT UAV buffer
whose entire aligned 1–128 MiB span matches an explicit operator
VICTORY_NRMB_RELEASE_RANGES hint may bind a local native backing during
resource creation, before its first descriptor. A separate bounded
128 MiB cumulative attempt budget prevents eager placement of every
resource. The existing resolver, residency limits, alias proofs,
coherence and physical Home Table remain authoritative. No raw address
is hardcoded and the hint is not an ownership proof.

Resource::Backing::NativeGpu holds the guest logical address separately
from the actual native Shadow reference. Object SRV/UAV creation and
the corresponding refresh route use that reference rather than selecting
a potentially different overlapping registration by guest address. The
GPU-facing buffer span and GetGPUVirtualAddress do not derive identity
from a CPU data pointer. Address-only/root views keep the existing
resolver and alignment fallback. New fully covered, aligned same-VA
slices may reuse a creation-bound local native buffer even if it is
not in the tile layout index, with the existing complete physical
proof, lifetime/remap and alias bounds checks. No independent native
buffer or staging allocation is made for those admitted slices.

The first class still relies on the existing Shadow/Home staging
baseline, demand restoration, raw CPU access guards and readback
fallback. This is a creation-bound native placement and identity
migration, NOT yet a standalone GPU-only allocation without permanent
CPU storage. Partial/scattered physical overlaps that cannot be
expressed as one exact affine native view remain compatibility paths.
No new hook of unverified RAGE allocator ABIs and no bypass of foreign
alias cooldown. A successful binding alone proves neither avoided PCIe
traffic nor a frame-time gain.

Keep the prior launch settings, set VICTORY_NRMB_NATIVE_BACKING=1 and
turn VICTORY_NRMB_PROVENANCE=0 for performance measurement. Check
"NRMB native creation binding installed" (or refusal), canonical alias
events, per-allocation admissions/cooldown and physical copies in the
audit. Windows compilation and gameplay validation are required.


## Build 206 — native producer lane, queue-ordered ownership handoff

The build 205 creation-bound canonical owner is the candidate identity,
not a GPU-only certificate. VICTORY_NRMB_NATIVE_PRODUCERS=1 enables the
new path (requires the existing NRMB VRAM/native backing configuration).
A declared GPU write is partitioned into currently protected, submitted
same-home pages and compatibility gaps. Protected ranges no longer
allocate compare slots or record the historical GPU hash compare.
If final send coverage is incomplete, the exact fallback descriptor
fetches the uncovered pieces unconditionally. Any skipped hash is
explicitly marked uncertain; later legacy compares cannot suppress a
fetch using that stale hash. Relay mode-2 comparisons replace it.
A fully covered native range bypasses the relay piece walk; full original
declarations leave the legacy pending/flight journal only after the
actual successful enqueue and fence proof. CPU faults, foreign/opaque
dependencies and remaps still use the authoritative Home Table and
existing materialization guards. No unverified resource is promoted
simply because it has a UAV descriptor or no observed Map calls.

Native foreign ownership handoff now accepts different native resources
at the same guest VA with the same exact physical identity, complete
alias guard, one consumer coordinate, no earlier eager writer and
no newer CPU bytes. With the new lane enabled, GPU-to-GPU handoff
queues directly without CPU fence waiting; up to 16 batches retain
allocator, list and backing references until engine fence completion.
Capacity or creation refusal retains old authority for normal fallback.
The existing direct queue orders subsequent consumers and CPU publication
behind the copy. No release-on-send eligible page uses this handoff.

Log cumulative native producer and native queue handoff counters plus
the existing per-frame timing and transfer counters. Compare repeated
same-scene runs with VICTORY_NRMB_NATIVE_PRODUCERS=0 and =1.
The permanent compatibility staging storage is still allocated for
these buffers; removing it requires a different CPU baseline and
restoration contract. This is a separate producer execution path,
not a completed replacement of Shadow or the whole VUM.
Windows compilation and rendering/streaming validation remain required.


## Build 207 — independent native allocation and transient transfers

Enable VICTORY_NRMB_NATIVE_STORAGE=1 with the build 205 creation binding
and existing exact release-range configuration. This selects only the
aligned, explicitly targeted local-write candidate family. The actual
D3D12 buffer lease now has its own NativeGpuStorage identity, retained by
the resource, canonical aliases and local page Home Table. Descriptor
creation and demand publication use that native allocation. The guest
address and host GPU address remain distinct.

For these allocations, resolve_registered no longer creates a full-size
shared D3D12 staging resource. A normal demand-zero Windows CPU baseline
preserves the compatibility merge and protected-page restoration contract.
The existing per-submission upload pool takes immutable dirty bytes and
retains them through the GPU fence. If packed-scatter preparation is not
available, a plain copy-only transient upload is used. If allocation of
that transfer fails, fail explicitly instead of dropping dirty bytes.
A CPU baseline allocation failure at creation retains the legacy path.
The GPU-vs-staging diagnostic mode is excluded from selection. No change
to the non-targeted buffers or texture storage.

The CPU baseline is still fully committed in virtual memory and may occupy
physical RAM. This build removes the permanent GPU-visible staging
allocation, not every RAM duplicate; do not interpret its cumulative
avoided staging count as equivalent RAM or PCIe savings. Shadow remains
a compatibility adapter for pending writes, raw CPU baseline access,
alias proofs and readback. Removing those dependencies and safely
discarding CPU baseline pages under native authority is a further step.

The NRMB native storage log reports live baseline bytes, cumulative
D3D12 staging bytes not allocated, and actual temporary upload usage.
Compare the same scene with storage enabled/disabled, with build 206
producer lane enabled in both tests. Windows compile and in-game
correctness remain to be verified.


## Build 210 — sparse CPU compatibility baseline

Enable VICTORY_NRMB_SPARSE_BASELINE=1 with the build 206 native producer
lane and build 207 native storage. This change starts from build 209
without reverting the intervening descriptor and guard improvements.
The allocation retains its stable CPU fallback VA, but exact 64 KiB
pages may now be physically decommitted (MEM_DECOMMIT) after the owning
GPU producer fence completes, all guest aliases remain guarded and
there is no active CPU lease, pending legacy write, merge or dirty
upload. The periodic sweep already runs under the submission lock.
It never waits for a new GPU fence or submits a readback to discard a
page; at most 128 pages are released per sweep. This is independent of
the existing XMem release-on-send quota and may work even when the
guest's physical section cannot itself be released.

The authoritative publication engine recommits the CPU page at its
original address, copies the full latest GPU version to both CPU
views, then restores guest protections. CPU baseline readers in
landing and placed copies now retain an access lease. Same-home GPU
producers and the existing native refresh tickets do not touch the
discarded reference. The diagnostics that compare GPU-visible staging
or force refresh reads are excluded from release.

Foreign owners with known competing native bindings, or pages that
already participated in a native handoff, keep their CPU reference.
An unexpected later foreign request for a discarded page uses the
existing publication fallback rather than orphaning an old baseline.
This is a deliberate safety limitation: ownership migration of a
discarded reference without RAM publication still needs a new source
reconstruction contract. It does not change ordinary native handoffs
for intact baselines. Mixed declarations may also prevent discard.

CSV and log distinguish current committed and decommitted baseline
bytes, cumulative decommit/recommit, refusal reasons and handoff
fallbacks. A cumulative release is not a lasting RAM saving. No claim
of a complete Shadow replacement or FPS improvement is made.
Windows compilation, tests and in-game validation are required.


## Build 211 — native storage family and GPU read leases

VICTORY_NRMB_ONE_HOME=1 enables general native allocation selection for
externally supplied DEFAULT buffer resources, including GPU read-mostly
and GPU-writable buffers. Selection no longer requires a manually listed
guest address. CPU upload/readback allocations, unknown intent, partial
64 KiB pages, and unsupported or refused allocations keep compatibility
storage. Native family storage has a live extent cap (default 512 MiB;
VICTORY_NRMB_NATIVE_STORAGE_MIB, 128–1024 MiB), in addition to existing
DXGI residency/VRAM admission. Explicit earlier pilot targets remain
available under their original selection rule. Only actual local
backings get the native CPU baseline and transient transfer contract.
Canonical affine alias reuse remains mandatory for sharing native
allocations; the existing full physical and mapping-lifetime proof
still applies.

In addition to guarded GPU writer ownership, the direct-queue resident
engine can now establish protected read leases for whole pages with
current GPU and CPU versions. Admission happens after the upload prelude,
excludes earlier/eager writes, all current writes, foreign GPU readers,
and known CPU consumers through every guest alias. Opaque callbacks and
native copy/fill preludes are excluded. The same send boundary confirms
the GPU version without a logical write. Future GPU reads can take the
existing native refresh bypass; a real CPU access revokes the read
lease without a readback. A later submitted GPU write transitions the
lease to writer ownership. Sparse CPU reference pages of read leases
are restored from the current hidden guest bytes rather than the GPU;
guest physical RAM is not released for these read leases. All conflicting
or unproven cases retain the compatibility publication path.

This is still not the complete autonomous One Home backend: storage
selection is at D3D12.X buffer creation, not before the RAGE allocator;
the report's RVA 0x193DE10 and allocator dispatch ABI are not validated
and are not hooked here. Shadow remains the compatibility adapter and
still owns ordinary refresh and landing for unqualified ranges.
Indirect and texture consumers have not all migrated. No unsupported
GPU-only assumption is made. Read-lease counters are not measured
performance savings. Test Windows compilation and the same scene with
the flag on/off; compare submit/refresh time, real transfer bytes and
actual committed baseline reduction.

The NativeGpuStorage allocation also owns a compact positive-only page
authority bitmap, updated at queue submission, handoff and publication
under the existing resident state lock. Exact GPU read tickets and
clean-refresh checks can now use an allocation-local atomic proof
bracketed by the owner's generation, without a global STATE lookup.
Absent bits, invalid epochs and mixed/foreign spans retain the original
authoritative lookup. Logical aliases must first be canonicalized.
Small resources are allocated lazily rather than eagerly at creation;
read-lease admission is bounded per frame as well as per submission.

Object-bound native buffers now also retain their exact backing in
placed buffer copies and indirect argument/count resolution. The
indirect window is limited to the actual bound object's remaining
extent. Placed copies still use the existing CPU compatibility
publication when required; this is not a claim that every copy has
become GPU-only. The read-lease class may occupy at most a quarter of
the existing resident budget, to avoid displacing GPU producers.
