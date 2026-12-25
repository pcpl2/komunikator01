# Kanał aktualizacji (plan 6)

Klient pobiera nowe wydania z tego samego serwera i portu UDP co rozmowy, ale osobnym protokołem QUIC o ALPN `komunikator-update/1`. Ten protokół i format wiadomości opisany niżej są **zamrożone na zawsze**: nowsze wersje głównego protokołu (`PROTOCOL_VERSION`) mogą się zmieniać, a stary klient wciąż musi umieć pobrać aktualizację z nowego serwera i odwrotnie. Zmiana formatu wymaga nowego ALPN (np. `komunikator-update/2`), a serwer powinien dalej obsługiwać `/1`. Kod: `crates/server/src/updates.rs`, `crates/protocol/src/update.rs`; założenia w specyfikacji, sekcja 6.9.

## Model zaufania

Tajny klucz podpisujący wydania (Ed25519) nigdy nie trafia na serwer: leży w sekretach repozytorium albo offline (docs/wydanie.md). Klient ufa wyłącznie manifestowi z poprawnym podpisem klucza wbudowanego w program, plikowi o zgodnym rozmiarze i skrócie SHA-256 oraz wersji ściśle nowszej od własnej (brak cofania wersji). Wrogi serwer może najwyżej nie podać aktualizacji.

Serwer ma wbudowany tylko klucz publiczny i sprawdza nim wydania przysyłane przez sieć (niżej). Przy wydawaniu plików klientom niczego nie weryfikuje: robi to klient.

## Połączenie

- TLS 1.3 z przypiętym odciskiem certyfikatu serwera, jak przy rozmowach; ALPN `komunikator-update/1`.
- Bez logowania.
- Jedno żądanie na połączenie: klient otwiera jeden dwukierunkowy strumień, wysyła żądanie i zamyka swoją stronę strumienia; serwer odpowiada, zamyka swoją stronę i kończy połączenie.
- Niepoprawne żądanie (nieznany rodzaj, zła długość, nadmiarowe bajty) serwer kończy zamknięciem połączenia z kodem 2, bez odpowiedzi.
- Limity: najwyżej 4 jednoczesne połączenia aktualizacji z jednego adresu IP i 20 łącznie; nadmiarowe połączenie jest od razu zamykane z kodem 3. Otwarcie strumienia i całe żądanie muszą zmieścić się w 10 s od nawiązania połączenia, odpowiedź z manifestem w kolejnych 10 s, a przesłanie pliku trwa najwyżej 10 minut; klient, który nie odbiera danych, traci połączenie po tym czasie. Po odczytaniu żądania serwer nie pozwala otworzyć kolejnych strumieni.

## Żądania i odpowiedzi

Wszystkie liczby w kolejności little-endian.

| Żądanie | Bajty |
|---|---|
| manifest | `01` |
| plik | `02`, długość nazwy (u8), bajty nazwy |

Odpowiedź na żądanie manifestu: długość (u32) i tyle bajtów pliku `data_dir/updates/manifest.bin`. Długość 0 oznacza brak wydania (brak pliku albo plik większy niż 4096 bajtów, `MAX_MANIFEST`).

Odpowiedź na żądanie pliku: długość (u64) i tyle bajtów pliku. Serwer wysyła plik tylko wtedy, gdy:

- nazwa jest dokładnie równa polu `file` bieżącego manifestu (odczytanemu bez sprawdzania podpisu),
- nazwa jest „zwykła”: 1–64 znaki `[A-Za-z0-9._-]`, nie zaczyna się od kropki (`plain_file_name`), więc nigdy nie jest ścieżką,
- plik `data_dir/updates/<nazwa>` istnieje, jest zwykłym plikiem (nie dowiązaniem symbolicznym; dowiązań serwer nie podąża, dotyczy to też `manifest.bin`) i ma najwyżej 64 MiB (`MAX_RELEASE_SIZE`).

W każdym innym przypadku odpowiedzią jest długość 0. Serwer nie czyta żadnej innej ścieżki niż `manifest.bin` i plik nazwany w manifeście. Plik jest wysyłany kawałkami po 64 KiB, bez wczytywania całości do pamięci. Jeśli plik skurczy się w trakcie wysyłania, serwer przerywa strumień (reset) zamiast udawać kompletną odpowiedź; klient i tak sprawdza rozmiar i skrót.

## Manifest

`manifest.bin` to koperta postcard:

```
SignedManifest { body: Vec<u8>, signature: ([u8; 32], [u8; 32]) }
```

`body` to postcard struktury `Manifest { version: { major: u16, minor: u16, patch: u16 }, file: String, size: u64, sha256: [u8; 32] }`. `signature` to 64 bajty podpisu Ed25519 (dwie połowy po 32 bajty) nad `"komunikator/release/v1" ‖ body`. Manifest nie może przekraczać 4096 bajtów.

## Publikowanie wydania

1. Na komputerze z kluczem offline: `komunikator-release sign --key <klucz> --exe komunikator.exe --out <katalog>` zapisuje do katalogu wyjściowego exe pod nazwą wydania oraz `manifest.bin`. Program okienkowy ma wbudowany znacznik `KOMUNIKATOR-RELEASE:<x.y.z>:KEY:<klucz publiczny hex>\0`; narzędzie podpisuje tylko exe z takim znacznikiem, bierze z niego wersję (opcjonalne `--version` musi się zgadzać) i wymaga, by wbudowany klucz był kluczem podpisującym. Dzięki temu nie da się podpisać innego programu, exe pod innym numerem wersji niż jego własny (zapomniane podbicie wersji kończy się wydaniem, które klienci po prostu pomijają, a nie pętlą instalacji) ani kompilacji z kluczem z samych zer.
2. `komunikator-cli --publish <katalog>` przekazuje oba pliki serwerowi. Robi to workflow „Wysłanie klienta znajomym”: [docs/wydanie.md](wydanie.md).

Pliki można też wgrać ręcznie do `data_dir/updates/`: najpierw plik wydania, potem `manifest.bin` jako `manifest.bin.tmp`, który na końcu przenosisz (`mv`) na `manifest.bin`. Klient nigdy nie dostanie wtedy manifestu wskazującego na brakujący plik ani niepełnego manifestu.

### Protokół wysyłania (`komunikator-publish/1`)

Ten sam port i przypięty odcisk, osobny ALPN. Nie ma logowania: uprawnieniem jest podpis klucza wydań. Jedno wydanie na połączenie, na jednym dwukierunkowym strumieniu:

1. Wysyłający: długość manifestu (u32) i manifest, w ciągu 10 s.
2. Serwer: jeden bajt odpowiedzi. `0` znaczy „przyślij plik”, każda inna wartość kończy rozmowę.
3. Wysyłający: dokładnie `size` bajtów pliku i koniec strumienia, w ciągu 10 minut.
4. Serwer: jeden bajt z wynikiem.

| Bajt | Znaczenie |
|---|---|
| 0 | przyślij plik |
| 1 | wydanie opublikowane |
| 2 | serwer ma już dokładnie to wydanie |
| 3 | serwer zbudowano bez klucza wydań |
| 4 | zły podpis albo manifest; plik musi się nazywać `komunikator-X.Y.Z.exe` i mieć od 1 bajta do 64 MiB |
| 5 | wersja nie jest nowsza od opublikowanej |
| 6 | trwa odbieranie innego wydania |
| 7 | plik nie zgadza się z manifestem |
| 8 | serwer nie może zapisać pliku |

Podpis i wersja są sprawdzane, zanim serwer przyjmie choć bajt pliku. Plik trafia pod nazwę tymczasową, a na właściwą dopiero po sprawdzeniu rozmiaru i skrótu; manifest jest podmieniany na końcu. Przerwane albo złe wysłanie niczego nie zmienia. Limity połączeń są takie jak w kanale aktualizacji.

Serwer czyta pliki przy każdym żądaniu, więc restart nie jest potrzebny. Numer wersji ma zawsze postać `x.y.z` (same cyfry); kompilacja z inną wersją w `Cargo.toml` się nie powiedzie.

## Argumenty ponownego uruchomienia (zamrożone)

Stara wersja uruchamia nową po podmianie pliku, przekazując jej swoje argumenty oraz `--updated` (i `--minimized`, gdy okno było schowane albo zminimalizowane). Dlatego każda przyszła wersja programu okienkowego musi przyjmować `--updated`, `--minimized` i `--data-dir <katalog>` w obecnym znaczeniu: tych argumentów nie wolno usunąć ani zmienić, bo nowy program, który ich nie zna, zakończyłby się błędem i nie mógłby się już zaktualizować.

## Logi

Dla każdego żądania serwer zapisuje adres IP, rodzaj żądania (`manifest` lub `file`) i liczbę wysłanych bajtów; odmowy z powodu limitu też trafiają do logu.
