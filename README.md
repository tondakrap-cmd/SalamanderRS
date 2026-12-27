# Salamander RS

Dvoupanelový správce souborů pro Linux, Windows a Android (Rust) inspirovaný
[Open Salamanderem](https://github.com/OpenSalamander/salamander). Ovládá se hlavně
z klávesnice. Jde o nezávislou implementaci, kód Open Salamandera nepřebírá.

Verze pro Linux a Windows je jedna aplikace nad GTK 4. Cílí na Ubuntu 24.04 a novější,
včetně LXQt (X11 i Wayland), na AlmaLinux / RHEL 9 a 10 s GNOME a na Windows 10 a 11.
Android má vlastní dotykové rozhraní nad stejným jádrem (kopírování, archivy, hledání).

## Instalace

Hotové balíčky jsou ke stažení v **[Releases](https://github.com/tondakrap-cmd/SalamanderRS/releases/latest)**:

| Systém | Balíček | Instalace |
|---|---|---|
| Ubuntu 24.04+ / Debian | `salamander-rs_<verze>-1_amd64.deb` | `sudo apt install ./salamander-rs_*_amd64.deb` |
| AlmaLinux / RHEL 9 a 10 | `salamander-rs-<verze>-1.x86_64.rpm` | `sudo dnf install ./salamander-rs-*.x86_64.rpm` |
| Windows 10 / 11 (64bit) | `salamander-rs-<verze>-setup.exe` | spustit; instaluje se jen pro aktuálního uživatele, bez práv správce |
| Android 8.0+ | `salamander-rs-<verze>.apk` | otevřít v telefonu a povolit instalaci z tohoto zdroje |

Na Linuxu se závislosti doinstalují automaticky; RPM nepotřebuje EPEL. Instalátor pro
Windows obsahuje vše potřebné včetně GTK, ale není digitálně podepsaný, takže SmartScreen
může před spuštěním varovat. Sestavení ze zdrojáků
popisuje kapitola [Sestavení](#sestavení).

### Aktualizace

Od verze 0.8.0 se program aktualizuje sám: jednou denně zjistí, jestli tu vyšla nová verze,
a oznámí ji tlačítkem dole v okně (na Androidu proužkem nad panely). Bez potvrzení nic
nestahuje ani neinstaluje.

- stažený balíček musí mít velikost a kontrolní součet SHA-256, které uvádí GitHub
- na Windows se program zavře, aktualizuje a znovu spustí; na Linuxu balíček nainstaluje `apt`
  nebo `dnf` a systém se zeptá na heslo správce (`pkexec`); na Androidu instalaci potvrdí uživatel
- ručně: *Nápověda → Zkontrolovat aktualizace…*; vypnout jde automatické hledání v *Nástroje →
  Nastavení… → Aktualizace* (na Androidu obojí v nabídce *Více*)
- program sestavený ze zdrojáků nebo rozbalený ze zipu a aplikace pro Android podepsaná jiným
  klíčem než oficiální vydání jen otevřou stránku vydání

GitHubu se neposílá nic než samotný dotaz na poslední vydání.

## Funkce

**Panely**
- sloupce Název (s ikonou podle MIME typu), Přípona, Velikost, Změněno, Práva
  (`rwxr-sr-t`), Vlastník:Skupina; viditelnost sloupců se nastavuje v *Zobrazit → Sloupce*
- adresáře vždy nahoře, řazení klikem na záhlaví nebo Ctrl+F3–F6; jména podle české abecedy
  (č za c, ch za h) a čísla podle hodnoty (`file2` před `file10`)
- informační řádek s položkou pod kurzorem (cíl symlinku, práva, vlastník)
- stavový řádek se součty výběru a volným místem na svazku
- automatická obnova při změnách na disku (inotify přes GIO)
- rychlé hledání: stačí začít psát jméno (podporuje `*` a `?`); háčky a čárky psát nemusíte,
  `prilis` najde i „Příliš“, stejně ve filtru a v hledání souborů
- filtr (Ctrl+F, pole vedle menu): s každým znakem omezí seznam aktivního panelu na jména se
  zadaným textem, i s `*` a `?`; hledá kdekoli ve jménu, nebo od začátku (Nástroje → Nastavení…).
  Každý panel má svůj filtr, Esc nebo přechod do jiné složky ho zruší. Operace i výběr se týkají
  jen toho, co je vidět
- historie (Alt+←/→); Backspace vrátí kurzor na adresář, ze kterého jste přišli
- volitelná položka `..` na prvním řádku panelu pro přechod do nadřazené složky
  (Nástroje → Nastavení…, Ctrl+,)
- až 10 rychlých složek: tlačítko s hvězdičkou před cestou v panelu je ukáže, uloží i odebere;
  z klávesnice Ctrl+Shift+0–9 (uložit) a Ctrl+0–9 (skok), i s českým rozložením
- Alt+F1 / Alt+F2 nebo tlačítko před cestou v panelu: místa, připojené i nepřipojené svazky
  (připojí se po Enter), záložky GTK, rychlé složky a historie; na Windows i složky OneDrive
  a knihovny SharePoint synchronizované do počítače
- pomalý disk, síťová složka nebo cloud program nezablokuje: ukáže se zpráva s animací, na co
  se čeká, a čekání lze zrušit (Esc)

**Soubory**
- kopírování a přesun s řešením konfliktů a průběhem (zachovává práva i časy); při konfliktu jde
  i **ponechat oba** soubory, druhý se uloží jako `jméno (2).txt`, a stejně vznikne kopie v téže složce
- okno operace ukazuje rychlost a zbývající čas a operaci jde pozastavit; když se data do cíle
  nejspíš nevejdou, program to řekne předem
- **práce na pozadí**: tlačítkem *Na pozadí* se panely hned uvolní a operace má řádek nad funkčními
  klávesami; její dotazy a chyby tam počkají, Ctrl+B ukáže její okno
- **vrácení poslední operace** (Ctrl+Z): kopírování, přesun, přejmenování, smazání do koše i nová
  složka nebo soubor, vždy po potvrzení; přepsané soubory se vrátit nedají
- *Soubor → Koš…* ukáže smazané položky a obnoví je na původní místo
- **nabídka pravého tlačítka** (i Shift+F10) v seznamu, ve stromu a v mapě velikostí
- **přetahování myší** do druhého panelu, na složku, do jiných aplikací a z nich: kopíruje, se
  Shiftem přesouvá a vždy se nejdřív zeptá
- když operace selže, protože soubor používá jiný program, napíše který
- koš (FreeDesktop) i trvalé mazání, přejmenování, nová složka (i `a/b/c`), nový soubor
- F4 otevře soubor ve výchozím textovém editoru prostředí
- symbolické odkazy (Ctrl+Shift+F5)
- schránka kompatibilní s Nautilem, PCManFM-Qt a Dolphinem (Ctrl+C/X/V)
- výpočet obsazeného místa (Alt+Shift+Enter)
- hledání souborů podle masky a obsahu (Alt+F7), i v textech Windows-1250, ISO 8859-2 a UTF-16
- **hledání duplicit** (Alt+Shift+F7) v označených složkách nebo v celém panelu: najde soubory se
  stejným obsahem; maže jen do koše, z každé skupiny aspoň jeden nechá a předtím obsah znovu porovná
- porovnání adresářů (Shift+F2) označí chybějící, novější a jinak velké soubory
- **porovnání dvou souborů** (Shift+F3) vedle sebe: dva označené, nebo soubor pod kurzorem se
  stejnojmenným v druhém panelu; text po řádcích, ostatní po bajtech
- **hromadné přejmenování** (Ctrl+M): maska jména a přípony s poli jako `[N]` jméno,
  `[C]` počítadlo nebo `[D]` datum, najít a nahradit, změna velikosti písmen; náhled předem
  ukáže výsledek i kolize a poslední přejmenování se dá vrátit (Ctrl+Z); funguje i na serveru
- výběr skupiny maskou (`*.rs;*.toml|target*`), invertování výběru

**Synchronizace složek** (Ctrl+S) mezi levým a pravým panelem, i se serverem SFTP
- oběma směry (vyhrává novější verze), doplnění jedním směrem, nebo zrcadlení, které na cílové
  straně i maže přebytečné; výchozí režim nic nemaže
- nejdřív ukáže seznam rozdílů, u každého jde směr změnit nebo ho vynechat; provede se až po
  potvrzení se součty
- porovnává velikost a čas, u místních složek na přání i obsah; časy souborů se zachovají
- smazané místní soubory jdou do koše, **na serveru se mažou trvale**; soubory změněné od
  porovnání se nepřepíšou a když se nezkopíruje vše, nic se nesmaže
- symbolické odkazy a nečitelné složky se vynechají a v seznamu je to vidět

**Náhled** (Ctrl+P) souboru pod kurzorem se zobrazí v místě druhého panelu a sleduje kurzor
- text (UTF-8, UTF-16, Windows-1250 i ISO 8859-2), obrázky včetně správného otočení fotek, obsah
  archivu nebo složky, ostatní soubory hexadecimálně; formáty obrázků podle knihovny gdk-pixbuf
- dokumenty do 50 MiB: první strana PDF, text Wordu (doc, docx, i s číslováním a tabulkami) a tabulky
  Excelu (xls, xlsx, xlsb); obrázky, grafy a vzhled dokumentů Word a Excel se neukazují a dokument
  s heslem nejde otevřít
- ukazuje začátek souboru (256 KiB), celý ho zobrazí F3; funguje i uvnitř archivů, tam se samy
  rozbalují jen soubory do 20 MiB
- u složky a archivu ukáže strom podsložek s velikostmi a pod ním soubory vybrané složky, jako kdysi
  XTree; velký strom se otevře jen s horními úrovněmi, složky s jedinou podsložkou se spojí do jednoho
  řádku (`java/cz/k4`) a hluboké větve se odsazují čím dál méně, celá cesta je pod stromem
- čtení složky trvá nejvýš asi sekundu, po přechodu do stromu se dočte (nejdéle 20 sekund); co se
  nestihne, je označené (`>` nebo `?` u velikosti)
- odkaz na složku pod kurzorem ukáže obsah cíle, stejně jako když se do něj vstoupí; do odkazů uvnitř
  stromu se nevstupuje
- ze serveru ani z cloudu nic sám nestahuje
- Tab přejde do náhledu a zpět, šipky v něm posouvají, Esc ho zavře; F5, F8 a další klávesy
  pracují dál se souborem v seznamu, jen ve stromu s vybranou složkou nebo souborem v něm
- ve stromu: → rozbalí nebo jde dovnitř, ← sbalí nebo jde ven, `*` rozbalí všechno pod složkou,
  Enter nebo dvojklik otevře složku v panelu, Tab přejde na soubory pod stromem
- psaní ve stromu hledá složku podle začátku jména i ve sbalených větvích (podporuje `*` a `?`,
  začít jde jen `?`, protože `*` rozbaluje): ↑/↓ další shoda, Backspace ubere písmeno, Esc hledání
  ukončí; co se cestou rozbalilo, se samo zase sbalí; v souborech pod stromem se hledá soubor

**Mapa velikostí** (Ctrl+G) aktivního panelu se zobrazí v místě druhého: čím větší soubor nebo
složka, tím větší plocha
- sleduje kurzor v seznamu, klepnutí v mapě naopak přesune kurzor v seznamu; Tab přejde do
  mapy a zpět
- barvy podle druhu souborů s legendou, po najetí myší jméno, velikost a podíl
- v mapě dvojklik nebo Enter otevře složku, Backspace jde ven, šipky vybírají, F3, F5, F6 a F8
  pracují s položkou vybranou v mapě, i hluboko ve složkách; Esc mapu zavře
- velikosti se počítají na pozadí a mapa se průběžně doplňuje; funguje i v archivech a na serveru

**Vlastnosti a oprávnění (Alt+Enter, Ctrl+F2)**
- typ souboru (MIME), velikost včetně obsahu adresáře, i-uzel, počet odkazů,
  časy vytvoření, změny, přístupu a změny i-uzlu
- práva pro vlastníka, skupinu a ostatní, SUID/SGID/sticky, zadání v osmičkové soustavě
- u více položek najednou třístavová zaškrtávátka: mění se jen bity, na které kliknete
- změna vlastníka a skupiny (chown/chgrp)
- nastavení času změny a přístupu
- rekurzivní použití na soubory i adresáře, jen soubory nebo jen adresáře,
  včetně sémantiky `chmod X`
- symbolické odkazy se nesledují: mění se vlastník a časy odkazu, ne cíle
- záložka *Kontrolní součty* spočítá MD5, SHA-1, SHA-256 a SHA-512 a porovná je se součtem
  vloženým z webu

**Archivy** (přes systémovou knihovnu libarchive)
- Enter na archivu ho otevře jako adresář, Backspace z kořene archivu vyjde ven;
  čtení zvládá zip, tar.gz/xz/zst/bz2, 7z, rar, iso, cpio, deb, rpm, cab a další
- F3/Enter na souboru v archivu ho rozbalí do soukromého dočasného adresáře a zobrazí/otevře
- F5 z archivu rozbalí vybrané položky, F5 do otevřeného archivu soubory přidá
  (stejnojmenné nahradí), F8 v archivu položky odstraní — zápis do zip, tar.*, 7z a cpio
- Alt+F5 zabalí výběr (zip, tar.gz, tar.xz, tar.zst, tar.bz2, tar, 7z),
  Alt+F9 rozbalí vybrané archivy, volitelně každý do vlastní složky
- ochrana proti „zip slip“: položky s `..` nebo cestou přes symbolický odkaz se nerozbalí,
  bity setuid/setgid se z archivu neobnovují

**Rozšířené atributy** (záložka *Rozšířené* ve Vlastnostech)
- příznaky souborového systému jako `chattr`/`lsattr` (neměnný, jen připisovat,
  nezálohovat, bez copy-on-write, …)
- POSIX ACL ve formátu `getfacl`/`setfacl` včetně výchozích ACL adresářů; mask se dopočítá;
  soubory s ACL mají ve sloupci Práva značku `+` jako v `ls -l`
- seznam, přidání, úprava a mazání xattr (text i binární hodnoty `0x…`)
- kopírování zachovává uživatelské xattr i ACL

**Vzdálené servery (SSH/SFTP)**
- databáze serverů (Ctrl+K) s filtrem (Ctrl+F; slova `ssh` a `sql` vyberou druh): adresa,
  port, uživatel, způsob ověření (automaticky, heslo, klíč), soubor s klíčem, počáteční adresář a další volby ssh (např. `-o ProxyJump=…`);
  servery jsou i v nabídce Alt+F1/Alt+F2
- vzdálený adresář se otevře v panelu jako `sftp://uživatel@server/cesta`:
  F5/F6 stahuje a nahrává (rekurzivně, se zachováním časů a práv), F3 zobrazí,
  F4 upraví kopii a každé uložení nahraje zpět, F2, F7, Shift+F4, F8, Ctrl+F2 (chmod),
  Ctrl+T otevře terminál se SSH přímo v aktuálním adresáři
- spojení obstarává systémový OpenSSH (`ssh -s sftp`), takže fungují `~/.ssh/config`,
  ssh-agent, klíče i ProxyJump; protokol SFTP je stejný, jaký používá moderní `scp`;
  další přenosy sdílejí ověřené spojení (ControlMaster), heslo se nezadává znovu
- neznámý klíč serveru je nutné výslovně potvrdit (zobrazí se otisk), změněný klíč ssh odmítne

**Databáze MariaDB a MySQL** (Ctrl+K → *Nová databáze…*, potom i v Alt+F1 / Alt+F2); měnit je jde jen obnovou ze zálohy
- databáze jsou složky a tabulky soubory s velikostí a přibližným počtem řádků; Enter nebo F3
  na tabulce i pohledu ukáže prvních 1000 řádků, náhled (Ctrl+P) také, Alt+Enter vlastnosti a sloupce
- Alt+Shift+Enter v seznamu databází postupně zjistí velikost, poslední změnu a počet řádků označených
  databází, bez označení všech, a doplní je do seznamu; mezitím jde pracovat dál a stejná klávesa zjišťování
  ukončí. Údaje zůstanou v seznamu do odpojení, doplní je i Alt+Enter a otevření databáze. Čas změny
  některé servery neznají nebo ho po restartu zapomenou
- tabulka se zobrazí jako mřížka s pevným záhlavím a čísly řádků: šířka sloupců se mění tažením okraje
  záhlaví (dvojklik ji přizpůsobí obsahu), Enter ukáže celou hodnotu i s konci řádků, Ctrl+C ji
  zkopíruje a Ctrl+Shift+C zkopíruje celý řádek pro tabulkový procesor (text, který by se tam spustil jako vzorec,
  dostane na začátek apostrof). Dlouhé hodnoty se dočtou ze serveru podle primárního klíče; bez něj, nebo
  nad 250 000 znaků, je k dispozici jen začátek a program na to upozorní.
  Když řádek mezitím někdo změní, program to ohlásí a staré hodnoty s novými nesmíchá. Ctrl+F hledá, F nechá jen řádky, které text obsahují — z těch načtených
- F5 do složky v druhém panelu databázi nebo vybrané tabulky zálohuje:
  - *SQL* — ke každé tabulce soubor `.sql` se strukturou i daty a zvlášť databáze (`_0_databaze.sql`),
    procedury (`_1_`), pohledy (`_2_`), triggery (`_3_`) a události (`_4_`). Ručně se obnovuje v pořadí
    `_0_`, tabulky, `_1_` až `_4_`, např. `mariadb --comments --default-character-set=utf8mb4 -u já -p firma < zakaznici.sql`
    Nové soubory nahradí starší zálohu až hotové a všechny najednou; když se některou část nepodaří
    přečíst, zůstane původní.
    Při přepsání starší zálohy celé databáze zmizí i její soubory, které už v databázi nic nemají;
    jejich seznam je na konci `_0_databaze.sql` a jiných souborů ve složce se to netýká
  - *CSV* pro Excel (středníky, desetinná čárka, UTF-8) — jen data, jako záloha nestačí. Text, který by
    Excel spustil jako vzorec (začíná např. `=` nebo `@`), dostane na začátek apostrof
- F5 ze složky zálohy (nebo z jejího `_0_databaze.sql`) do panelu s databázovým serverem databázi
  obnoví, i na jiný server a pod jiným jménem; označit jde i víc záloh najednou
  - obnovuje se jen celá databáze ze zálohy do SQL. Předem se ověří, že jsou všechny soubory a mají konec
  - existující databázi program nepřepíše. Když se volba *Při obnově nepřepisovat existující databázi*
    v Nastavení → Databáze vypne, zeptá se a tabulky ze zálohy nahradí stejnojmenné, ostatní zůstanou
  - když se obnova tabulek nepodaří nebo ji zrušíte, nově založená databáze se zase odstraní. Chyba
    v procedurách, pohledech, triggerech nebo událostech se jen ohlásí a data zůstanou
  - účet potřebuje právo databázi vytvořit a zapisovat do ní. Procedury, pohledy, triggery a události
    mají v záloze vlastníka (`DEFINER`); jiného než sebe smí nastavit jen účet správce a bez toho
    vlastníka na novém serveru nebudou fungovat. Obnovené události se na serveru začnou spouštět,
    když tam plánovač běží
  - záloha z MySQL 8 nemusí jít obnovit do MariaDB a naopak, protože se liší řazením textu
  - na nastavení kódování serveru nezáleží, spojení si program nastavuje sám na utf8mb4. Když server
    při obnově přesto nějakou hodnotu změní, program to ohlásí a databázi nechá, jak je
  - co by selhalo, zjistí program předem a nic nezmění: neúplnou zálohu, příkaz delší než
    `max_allowed_packet` serveru nebo tabulky a pohledy lišící se jen velikostí písmen na serveru, který je
    nerozlišuje
  - obnovu dělá program `mariadb` nebo `mysql`, který bývá ve stejné složce jako `mariadb-dump`
- dvě věci program pro zálohu zapíše jinak, než jsou v databázi, a Salamander na ně po záloze
  upozorní: čísla `FLOAT` s více než 6 platnými číslicemi zaokrouhlí a bajty, které v kódování sloupce
  nic neznamenají (v cp1250 jich je pět), nahradí otazníkem
- když server vnucuje účtu jiné kódování (`init_connect`, `skip-character-set-client-handshake`)
  a databáze má jména s diakritikou, záloha do SQL se odmítne, protože by je program pro zálohu poškodil
- tabulky InnoDB jsou v záloze ze stejného okamžiku, jiná úložiště (MyISAM) za běhu databáze nemusí být
- zálohu do SQL dělá `mariadb-dump` nebo `mysqldump`, který musí být na počítači (Ubuntu:
  `mariadb-client`); program ho najde, nebo se cesta zadá v Nastavení → Databáze
- práva účtu: k procházení, exportu do CSV a záloze tabulek a pohledů stačí `SELECT` a `SHOW VIEW`,
  která nic změnit nedovolí. Triggery a události server ukáže jen účtu s právy `TRIGGER` a `EVENT`,
  ta je však dovolují i vytvářet a mazat. Procedury a funkce omezený účet většinou nevidí. Co účet
  nevidí, v záloze chybí; `_0_databaze.sql` uvádí, čeho se to může týkat. Dřívější úplnější zálohu
  takový účet nepřepíše
- spojení se šifruje, když to server umí; jinak je v panelu *NEŠIFROVÁNO*. Starý server, který umí jen
  zastaralé šifrování, potřebuje volbu *Nešifrovat*. Totožnost serveru se
  ověřuje jen při volbě *Vždy a ověřit certifikát serveru*
  (`mysqldump` ve Windows pak potřebuje i soubor s certifikátem autority)

**OneDrive a Google Drive** (*Vzdálené → Cloudové účty*, Ctrl+Shift+K)
- složky v cloudu se otevřou v panelu jako `onedrive://účet/cesta` nebo `gdrive://účet/cesta`;
  F5/F6 kopíruje a přesouvá i přímo mezi dvěma účty, F3 zobrazí, F4 upraví kopii a každé uložení
  nahraje zpět, F2, F7, Shift+F4; smazané soubory (F8) jdou do koše služby
- přihlášení proběhne v prohlížeči, heslo aplikace nevidí; přístup k účtu je uložený zašifrovaný
  klíčem z trezoru hesel, takže se při prvním použití zadává hlavní heslo
- každý účet potřebuje vlastní [registraci](#registrace-pro-cloud); kopírování mezi cloudem
  a serverem nebo archivem jde zatím jen přes místní složku

**Ukládání hesel** — volitelné, pro každý server zvlášť
- hesla jsou v trezoru `~/.config/salamander-rs/vault` (práva 0600), každé zvlášť zašifrované
  XChaCha20-Poly1305 a svázané s id serveru; klíč se odvozuje z hlavního hesla pomocí
  Argon2id (libsodium, profil „moderate“, 256 MiB), hlavní heslo se nikam neukládá
- po změně adresy, portu, uživatele nebo voleb ssh se uložené heslo serveru smaže, aby se
  neposlalo jinam; přejmenování serveru ho zachová
- odemčený klíč je jen v paměti (uzamčené stránky, při zamčení se přepíše nulami);
  trezor se zamkne po 15 minutách nečinnosti, při ukončení nebo ručně (Vzdálené → Zamknout)
- heslo se do `ssh` předává přes SSH_ASKPASS a soukromý Unix socket s jednorázovým tokenem —
  nikdy na příkazové řádce, v proměnných prostředí ani v souboru
- seznam serverů (`~/.config/salamander-rs/servers`) hesla neobsahuje

**Log vzdálených operací** — `~/.local/state/salamander-rs/remote.log` (0600, rotace po 5 MiB):
připojení a odpojení, žádosti o ověření, přijetí či odmítnutí klíče serveru s otiskem,
výpisy adresářů, každé stažení, nahrání, smazání, přejmenování, chmod a chyby; nikdy hesla.
Zobrazí se přes Vzdálené → Log vzdálených operací.

**Prohlížeč (F3)** — text/hex (H), zalamování (W), hledání (Ctrl+F, F3/Shift+F3), Esc zavře.
Texty mimo UTF-8 pozná a zobrazí: UTF-16, Windows-1250 a ISO 8859-2. Když se u krátkého textu
splete, jde kódování vybrat vpravo dole (E další, Shift+E předchozí).
Dokumenty PDF, Word a Excel (do 256 MiB) zobrazí čitelně, H přepne na jejich data. V PDF posouvají
PgUp/PgDn, ←/→ jde na předchozí a další stranu, Home/End na první a poslední, +/- nebo Ctrl+kolečko
mění velikost a 0 ji vrátí na šířku okna; hledat v PDF zatím nejde.

Úplný přehled kláves je v aplikaci pod F1.

### Odlišnosti na Windows

- místo práv a vlastníka se zobrazují atributy (R jen pro čtení, H skrytý, S systémový,
  A archivovat) a dají se měnit ve Vlastnostech; ACL, příznaky a xattr nejsou k dispozici
- Alt+F1 / Alt+F2 nabízí jednotky; Ctrl+T otevře Windows Terminal, jinak příkazový řádek
- schránka se soubory spolupracuje s Průzkumníkem, mazání používá Koš Windows
- symbolické odkazy lze vytvářet jen v režimu pro vývojáře nebo jako správce
- vzdálené servery potřebují „Klienta OpenSSH“ (volitelná součást Windows); ten neumí
  sdílet spojení, takže se pro každý přenos navazuje nové a zadané heslo si aplikace
  do odpojení pamatuje v paměti
- nastavení, servery a trezor jsou v `%LOCALAPPDATA%\salamander-rs`

### Android

- na výšku je vidět jeden panel (přepíná se kartou nebo přejetím prstem), na šířku a na
  tabletu oba; klepnutí na ikonu nebo podržení řádku soubor označí
- **vzhled pro tablet** se na displeji od 600 dp zapne sám: hustý seznam se sloupci (klepnutí na
  záhlaví řadí, každý panel zvlášť), nahoře nabídky, dole tlačítka F2–F8 a barvy podle systému
  - klepnutí soubor vybere, druhé ho otevře, podržení označí; panel sám ukáže změny na disku
  - v nabídce *Zobrazit* se volí velikost písma, sloupce Přípona a Práva, lišta tlačítek i návrat
    ke vzhledu pro telefon; zpátky vede *Více → Zobrazení → Vzhled pro tablet*
  - v okně užším než 600 dp je vzhled pro telefon vždy
- **mapa velikostí** (*Zobrazit → Mapa velikostí*, Ctrl+G) aktivního panelu v místě druhého, v zařízení,
  v archivech i na vzdálených úložištích: klepnutí vybere v panelu položku, ve které soubor leží,
  dvojí klepnutí k němu přejde; rámečky ukazují, s čím pracují operace, klepnutí zruší dřívější
  označení; po změně souborů se mapa za chvíli přepočítá, hluboko v podsložkách až po návratu
  z jiné aplikace nebo příkazem *Obnovit*
- kopírování, přesun, mazání, přejmenování, nové složky a soubory, řešení konfliktů, hledání
  podle masky a obsahu, vlastnosti s kontrolními součty, sdílení a otevírání v jiných aplikacích
- archivy se procházejí jako složky; lze je vytvářet, rozbalovat, doplňovat i z nich mazat
- pomalá karta nebo USB disk aplikaci nezastaví: ukáže se zpráva s animací, na co se čeká,
  a otevírání lze zrušit (tlačítkem Zrušit nebo Zpět)
- úložiště některých telefonů se starším Androidem nedovolí nastavit práva a čas souboru;
  kopie tam pak má aktuální datum
- **OneDrive a Google Drive** (*Více → Cloudové účty* nebo klepnutí na cestu): složky v cloudu se
  procházejí a kopírují jako místní, i přímo mezi dvěma účty; přerušený přenos nechá původní
  soubor beze změny a smazané položky jdou do koše služby
- dokumenty Google se stahují převedené do formátů Office; soubor otevřený z cloudu v jiné
  aplikaci je jen kopie, její změny se zpět nenahrávají; archivy v cloudu je třeba nejdřív stáhnout
- přihlášení probíhá v prohlížeči, aplikace heslo nevidí a přihlášení ukládá zašifrované klíčem
  z telefonu; každý účet potřebuje vlastní [registraci](#registrace-pro-cloud)
- aplikace žádá o přístup ke všem souborům, jinak by viděla jen svou vlastní složku; internet
  používá jen pro cloudové účty, servery a ke zjištění a stažení nové verze z GitHubu
- **servery SFTP** (*Více → Servery a síťové disky* nebo klepnutí na cestu): adresář serveru se otevře jako
  `sftp://název/cesta` a kopíruje se i přímo mezi servery a cloudem; přihlášení heslem, soukromým
  klíčem (OpenSSH i PEM, také s heslem) nebo s dalším kódem
  - při prvním připojení ukáže otisk klíče serveru k potvrzení; server se změněným klíčem odmítne,
    dokud nepoužijete *Zapomenout klíč serveru*
  - uložená hesla šifruje klíč v zabezpečeném úložišti Androidu, hlavní heslo jako na počítači
    proto není potřeba; záznam práce je v témže okně a hesla neobsahuje
  - server nemá koš, mazání je trvalé; odkazy na složky lze otevřít, ale ne kopírovat;
    `~/.ssh/config`, ssh-agent ani ProxyJump tu nejsou
- **síťové disky SMB** (sdílené složky Windows, NAS a Samby) se přidávají ve stejném okně a otevřou
  se jako `smb://název/cesta`; kopíruje se i přímo mezi nimi, servery SFTP a cloudem
  - každý disk je jedna sdílená složka; přihlášení jménem a heslem, případně s doménou, nebo bez
    účtu, pokud to server dovolí; stará verze SMB 1 podporovaná není
  - ani tady není koš, mazání je trvalé; složku, která je na serveru ve skutečnosti odkazem jinam
    nebo na kterou vede odkaz vedle ní, aplikace nesmaže ani nepřesune, aby se neztratily cizí soubory
- smazané soubory jdou do koše aplikace (skrytá složka `.SalamanderRS-Trash` na každém úložišti),
  odkud je lze vrátit na původní místo; koš najdete po klepnutí na cestu, vysypává se v *Více*
- soubor jde bez jiné aplikace *Zobrazit* (text v několika kódováních nebo hexadecimálně,
  s hledáním) a *Upravit*, pokud je to text v UTF-8 do 1 MiB; soubor z cloudu nebo ze serveru se
  po uložení nahraje zpět, a když ho mezitím změnil někdo jiný, aplikace se zeptá
- *Náhled* ukáže obrázek, první stranu PDF nebo text; na tabletu může být místo druhého panelu
- *Atributy* změní čas poslední změny, na serveru SFTP i přístupová práva, také v celé složce
- označit jde i podle masky (`*.jpg;*.png|tmp*`) nebo podle rozdílů mezi panely
- každý panel má historii a až deset složek jde uložit mezi rychlé (★ po klepnutí na cestu)
- s klávesnicí fungují stejné zkratky jako na počítači (F1 ukáže přehled), psaní písmen hledá jméno
- myší: klepnutí vybere, druhé otevře, pravé tlačítko ukáže nabídku, Ctrl a Shift označují;
  soubory jdou přetáhnout do druhého panelu, do jiného okna aplikace i do jiných aplikací a zpět
- soubory sdílené z jiné aplikace uloží volba *Uložit do Salamandera*
- *Více → Aplikace → Nové okno* otevře další okno; soubory přenáší vždy jen jedno z nich
- chybí hromadné přejmenování, synchronizace složek, strom složek v náhledu, vracení operací,
  porovnání dvou souborů a hledání duplicit

## Registrace pro cloud

Microsoft i Google chtějí, aby se aplikace přistupující k souborům ohlásila vlastním
identifikátorem. Registrace je zdarma a dělá se jednou; ID se pak zadá u účtu v aplikaci.

### OneDrive (osobní i firemní)

1. Na <https://entra.microsoft.com> otevřete *App registrations → New registration*.
2. Jako podporované účty zvolte *Accounts in any organizational directory and personal Microsoft
   accounts*; jedna registrace pak slouží osobnímu i firemnímu OneDrive.
3. U *Redirect URI* vyberte *Public client/native (mobile & desktop)* a zadejte `http://localhost`.
4. Po vytvoření zkopírujte *Application (client) ID*.
5. V *API permissions* přidejte delegovaná oprávnění Microsoft Graph `Files.ReadWrite.All`,
   `offline_access` a `User.Read`.
6. V aplikaci v *Cloudové účty* zvolte *Přidat OneDrive* a vložte ID. Tenant vyplňte jen
   u registrace omezené na jednu organizaci.

Firma může vyžadovat, aby aplikaci schválil její správce.

### Google Drive

1. Na <https://console.cloud.google.com> založte projekt a v *APIs & Services → Library* povolte
   *Google Drive API*.
2. Nastavte obrazovku souhlasu: typ *External* a v části *Audience* aplikaci zveřejněte
   (*In production*). Ve stavu *Testing* platí přihlášení jen 7 dní.
3. V *Clients* vytvořte klienta typu *Desktop app* a zkopírujte *Client ID* a *Client secret*.
4. V aplikaci v *Cloudové účty* zvolte *Přidat Google Drive* a vložte obě hodnoty.

Google při přihlášení upozorní, že aplikace není ověřená; pokračuje se přes *Advanced → Go to …*.
Zobrazuje se *Můj disk*, sdílené disky a *Sdíleno se mnou* ne.

## Sestavení

Na Ubuntu 24.04+ (nebo ve WSL2 s WSLg):

```bash
sudo apt install build-essential pkg-config libgtk-4-dev libarchive13t64 libsodium23 openssh-client
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh   # Rust ≥ 1.95
cargo test
cargo run -- ~/Dokumenty        # volitelně adresář pro levý panel
```

Vývojové balíčky libarchive a libsodium nejsou potřeba. Pokud jsou nainstalované (na Archu
vždy), použije se jejich verze knihovny, jinak `libarchive.so.13` a `libsodium.so.23`.

Balíček `.deb`:

```bash
cargo install cargo-deb
cargo deb
sudo apt install ./target/debian/salamander-rs_*_amd64.deb
```

Balíček `.rpm` pro AlmaLinux / RHEL 9 a 10 (GNOME):

```bash
packaging/rpm/build-rpm.sh       # → target/rpm/salamander-rs-<verze>-1.x86_64.rpm
sudo dnf install ./salamander-rs-*.x86_64.rpm     # na AlmaLinuxu
```

Skript potřebuje `rpmbuild` a statickou `libsodium.a` (Ubuntu: `libsodium-dev`, jinak
`SODIUM_STATIC_DIR`). libsodium je přilinkovaná staticky, takže balíček vyžaduje jen
balíčky z BaseOS a AppStream (`gtk4` ≥ 4.12, `libarchive`, `openssh-clients`), EPEL není
potřeba. Binárka sestavená na Ubuntu 24.04 běží i s glibc 2.34 z AlmaLinuxu 9 (novější
symboly používá Rust jen jako volitelné) a skript to po sestavení zkontroluje.

Nastavení (okno Nástroje → Nastavení…, poslední adresáře, velikost okna, sloupce,
rychlé složky, filtr) se ukládá
do `~/.config/salamander-rs/config`.

### Windows

Instalátor se sestavuje na Linuxu křížovým překladem:

```bash
sudo apt install mingw-w64 nsis librsvg2-bin imagemagick libglib2.0-dev-bin zip
rustup target add x86_64-pc-windows-gnu
packaging/windows/build-windows.sh     # → target/windows/salamander-rs-<verze>-setup.exe a .zip
```

Knihovny (GTK 4, libarchive, libsodium) si skript stáhne hotové z conda-forge. Zip obsahuje
totéž co instalátor; stačí ho rozbalit a spustit `bin\salamander-rs.exe`.

GitHub Actions (`.github/workflows/windows.yml`) při každém pull requestu a změně větve
`main` sestaví instalátor a na skutečných Windows spustí testy a zkusí aplikaci nainstalovat,
spustit a odinstalovat. Instalátor i snímek obrazovky jsou ke stažení u daného běhu. Samotné
testy pro Windows sestaví `packaging/windows/build-windows.sh --tests`.

### Android

```bash
sudo apt install cmake ninja-build     # dále JDK 17+, Gradle 8.13+ a Android SDK s NDK r27+
rustup target add aarch64-linux-android armv7-linux-androideabi x86_64-linux-android
export ANDROID_HOME=~/Android/Sdk
android/build-android.sh               # → target/android/salamander-rs-<verze>.apk
```

Skript stáhne a sestaví libarchive, xz, zstd a bzip2, přeloží jádro v Rustu (`src/mobile.rs`,
`src/android.rs`) a zabalí ho s rozhraním v Kotlinu (`android/app`). Bez vlastního klíče
(`SALAMANDER_KEYSTORE`, viz začátek skriptu) je APK podepsané místním ladicím klíčem: jde
nainstalovat, ale aktualizace musí být podepsaná stejným klíčem.

### Testy na GitHubu

Při každém pull requestu proběhnou testy pro Linux (`linux.yml`) a Windows (`windows.yml`) a při
změně kódu se sestaví i Android (`android.yml`). Ručně je jde spustit v *Actions*.

### Vydání

Vydání připraví GitHub Actions (`.github/workflows/release.yml`):

1. Zvyšte verzi v `Cargo.toml`, do `packaging/release-notes/<verze>.md` napište, co je nového,
   a změny dostaňte do větve `main`.
2. Na GitHubu otevřete *Actions → Release → Run workflow* a spusťte ho z větve `main`.
3. Workflow sestaví a vyzkouší balíčky pro všechny systémy a založí koncept vydání. Ten najdete
   v *Releases*; zkontrolujte ho, otevřete ikonou tužky a dole pod soubory zveřejněte tlačítkem
   *Publish release*.

Zveřejněné vydání začnou nabízet nainstalované programy (`src/update.rs`, `Updates.kt`). Hledají
poslední vydání, které není koncept ani *pre-release*, podle značky `v<verze>` a balíčky podle
jmen, která jim dává workflow; neměňte je. Text od nadpisu „Co je nového“ se ukáže uživateli.

APK se podepisuje stálým klíčem, aby šla nová verze nainstalovat přes starou. Klíč se vytváří
jen jednou, ve Windows v PowerShellu:

```powershell
& {
  $ErrorActionPreference = 'Stop'
  $folder = "$HOME\SalamanderRS-klic"
  New-Item -ItemType Directory $folder | Out-Null
  $password = [guid]::NewGuid().ToString('N')
  $key = New-SelfSignedCertificate -Type Custom -Subject 'CN=Salamander RS' -KeyAlgorithm RSA -KeyLength 4096 -HashAlgorithm SHA256 -KeyExportPolicy Exportable -KeyUsage DigitalSignature -NotAfter (Get-Date).AddYears(30) -CertStoreLocation Cert:\CurrentUser\My
  Export-PfxCertificate $key "$folder\salamander-rs.pfx" -Password (ConvertTo-SecureString $password -AsPlainText -Force) | Out-Null
  Remove-Item $key.PSPath -DeleteKey
  [Convert]::ToBase64String([IO.File]::ReadAllBytes("$folder\salamander-rs.pfx")) | Set-Content "$folder\ANDROID_KEYSTORE_BASE64.txt"
  $password | Set-Content "$folder\ANDROID_KEYSTORE_PASSWORD.txt"
  explorer $folder
}
```

V otevřené složce jsou dva textové soubory. V repozitáři v *Settings → Secrets and variables →
Actions → New repository secret* založte podle nich dvě tajné hodnoty: název je jméno souboru
bez `.txt`, hodnota jeho obsah. Složku si pak bezpečně zálohujte a nikam ji nezveřejňujte. Bez
klíče nejde vydat aktualizaci, která by se nainstalovala přes starší verzi.

### Testy vzdálených funkcí

Testy SFTP potřebují `sftp-server` a testy spojení neprivilegovaný `sshd` na 127.0.0.1:2222
s klíčem `~/srs-sshtest/client_ed25519` (bez nich se přeskočí). Stačí rozbalit balíčky
`openssh-server` a `openssh-sftp-server` (`dpkg-deb -x … ~/srs-sshtest/root`) a spustit
`sshd -f` s vlastní konfigurací (`UsePAM no`, `HostKey` a `AuthorizedKeysFile` v témže adresáři).

Testy síťových disků si samy spustí vlastní `smbd` (balíček `samba`) na volném místním portu;
potřebují k tomu práva správce a bez nich nebo bez Samby se přeskočí.

Testy databází spustí vlastní `mariadbd` (balíčky `mariadb-server-core` a `mariadb-client`), jinak
se přeskočí. Jiný server, např. MySQL, se zkouší s proměnnou
`SALAMANDER_TEST_DATABASE=adresa:port:uživatel:heslo`; testy na něm na chvíli založí
databáze `sal_firma`, `sal_kopie`, `sal1firma`, `sal_obnova`, `sal_kody`, `sal_kody_nova` a několik databází a účtů s náhodným jménem. Když některá
databáze už existuje, test skončí chybou a nechá ji být; cizích účtů a spojení se nedotkne.

## Licence

GPL-3.0-or-later

Porovnání řádků dvou souborů (`src/filediff.rs`) pochází z projektu
[RustyFiles](https://github.com/gelenmedya/rustyfiles), © 2026 Özer Güzel, licence MIT; její text
je v [assets/licenses/rustyfiles.txt](assets/licenses/rustyfiles.txt) a v okně *O aplikaci*.
Odtud je i inspirace k několika dalším funkcím.

Dokumenty PDF, Word a Excel čtou knihovny [craft-libs](https://github.com/storytold/craft-libs)
(MIT nebo Apache 2.0) připnuté v `Cargo.toml` na jeden commit; licence jsou v
[assets/licenses/craft-libs.txt](assets/licenses/craft-libs.txt) a v okně *O aplikaci*.
