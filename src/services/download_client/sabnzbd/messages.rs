//! What SABnzbd says when it blames the release, in every language it ships.
//!
//! Only these texts end a grab as a failed download, which blocklists the
//! release and deletes its data. Everything else leaves the job waiting,
//! wordings this list doesn't know included, so a list that has gone out of
//! date never deletes anything.
//!
//! Left out because they can also mean trouble on SABnzbd's machine:
//! `Unpacking failed, %s` and `Repairing failed, %s` (any error, a full disk
//! with an older 7-Zip or par2 too), `File join of %s failed`, and `Invalid
//! par2 files or invalid PAR2 parameters` (mostly the user's own parameters,
//! says SABnzbd's source).
//!
//! Generated from SABnzbd's own catalogs, not edited by hand. To refresh, add
//! its newest release tag to the end of:
//! `python3 -I scripts/sabnzbd-messages.py 3.7.2 4.5.5 5.0.4 5.2.0`

/// A message in English, which a language without a translation shows, and
/// its translations. `%s` is where SABnzbd fills something in.
pub(super) type Message = (&'static str, &'static [&'static str]);

/// The release is at fault.
pub(super) const RELEASE_AT_FAULT: &[Message] = &[
    (
        "Repair failed, not enough repair blocks (%s short)",
        &[
            "Oprava se nezdařila, nedostatek bloků k opravě (chybí %s)", // cs
            "Reparation mislykkedes, ikke nok reparation blokke (%s mangler)", // da
            "Reparatur fehlgeschlagen. Nicht genug Reparatur-Blöcke vorhanden (%s zu wenig)", // de
            "Ha fallado la reparación, no existen bloques de reparación suficientes (%s short)", // es
            "Korjaaminen epäonnistui, ei tarpeeksi korjauslohkoja (%s puuttuu)", // fi
            "Échec de la réparation, pas assez de blocs de réparation (manque %s)", // fr
            "תיקון נכשל, אין מספיק גושי תיקון (%s קצר)",                         // he
            "Riparazione fallita, blocchi di riparazione insufficienti (%s mancanti)", // it
            "Mislykket reparasjon, finner ikke nødvendige reparasjonsblokker (%s mangler)", // nb
            "Reparatie mislukt, te weinig herstelblokken (%s tekort)",           // nl
            "Naprawa nie powiodła się, brak wystarczającej ilości bloków naprawczych (brakuje %s)", // pl
            "Reparação falhou. Blocos de reparação insuficientes (faltam %s)", // pt_BR
            "Reparare nereuşită, blocuri reparare insuficiente (%s mai puţin)", // ro
            "Ошибка исправления: недостаточно блоков восстановления (не хватает %s)", // ru
            "Погрешна поправка, нема довољно блокова за поправку (фали %s)",   // sr
            "Misslyckad reparation, finns ej tillräckligt med reparationsblock (%s saknas)", // sv
            "Tamir başarısız oldu, kafi derecede tamir bloku yok (%s eksik)",  // tr
            "修复失败，修复块不足 (缺 %s 块)",                                 // zh_CN
        ],
    ),
    (
        "Some files failed to verify against \"%s\"",
        &[
            "U některých souborů se nepodařilo ověřit soulad s „%s“", // cs
            "Überprüfung einiger Dateien mittels %s fehlgeschlagen",  // de
            "Han fallado algunos ficheros al verificarse \"%s\"",     // es
            "Jotkin tiedostot eivät varmentuneet \"%s\" kanssa",      // fi
            "Certains fichiers n'ont pas pu être vérifiés \"%s\"",    // fr
            "מספר קבצים נכשלו בוידוא מול \"%s\"",                     // he
            "Alcuni file non hanno superato la verifica rispetto a \"%s\"", // it
            "Sommige bestanden konden niet geverifieerd worden met \"%s\"", // nl
            "Weryfikacja niektórych plików względem \"%s\" nie powiodła się", // pl
            "Alguns arquivos falharam na verificação de \"%s\"",      // pt_BR
            "Unele fişiere nu au fost verificate corect cu \"%s\"",   // ro
            "Некоторые файлы не прошли проверку «%s»",                // ru
            "Неке датотеке нису проверене \"%s\"",                    // sr
            "Bazı dosyalar \"%s\" ile kontrolde başarısız oldu",      // tr
            "部分文件的验证结果与 \"%s\" 不符",                       // zh_CN
        ],
    ),
    (
        "RAR files failed to verify",
        &[
            "Ověření souborů RAR se nezdařilo",               // cs
            "RAR filer kunne ikke bekræfte",                  // da
            "RAR-Datei konnten nicht überprüft werden",       // de
            "No se han podido verificar los archivos RAR",    // es
            "RAR arkistoja ei voitu varmentaa",               // fi
            "Echec lors de la vérification des fichiers RAR", // fr
            "קבצי RAR נכשלו בוידוא",                          // he
            "Verifica dei file RAR fallita",                  // it
            "RAR bestanden zijn niet verifieerbaar",          // nl
            "Verificarea fișierelor RAR a eșuat",             // ro
            "RAR dosyaları kontrolde başarısız oldu",         // tr
            "RAR 文件验证失败",                               // zh_CN
        ],
    ),
    (
        "Unpacking failed, unable to find %s",
        &[
            "Rozbalování selhalo, nezdařilo se najít %s", // cs
            "Udpakning mislykkedes, kunne ikke finde %s", // da
            "Entpacken fehlgeschlagen. Konnte %s nicht finden.", // de
            "Error al descomprimir; Imposible encontrar %s", // es
            "Purkaminen epäonnistui, %s ei löydy",        // fi
            "Échec de l'extraction, %s n'a pas été trouvé", // fr
            "פריקה נכשלה, לא היה ניתן למצוא את %s",       // he
            "Estrazione fallita, impossibile trovare %s", // it
            "Utpakking mislyktes, kunne ikke finne %s",   // nb
            "Uitpakken mislukt, kan %s niet vinden",      // nl
            "Rozpakowywanie nie powiodło się, nie można znaleźć %s", // pl
            "A descompactação falhou. Não foi possível encontrar %s", // pt_BR
            "Dezarhivare nereuşită, nu pot găsi %s",      // ro
            "Ошибка распаковки: не удаётся найти %s",     // ru
            "Погрешно распакивање, не може да се нађе %s", // sr
            "Uppackning misslyckades, gick inte att hitta %s", // sv
            "Açma başarısız oldu, %s bulunamıyor",        // tr
            "解压失败，找不到 %s",                        // zh_CN
        ],
    ),
    (
        "Unpacking failed, CRC error",
        &[
            "Rozbalování selhalo, CRC chyba",            // cs
            "Udpakning mislykkedes, CRC-fejl",           // da
            "Entpacken fehlgeschlagen. CRC-Fehler",      // de
            "Error de CRC al descomprimir",              // es
            "Purkaminen epäonnistui, CRC virhe",         // fi
            "Échec de l'extraction, erreur CRC",         // fr
            "פריקה נכשלה, שגיאת CRC",                    // he
            "Estrazione fallita, errore CRC",            // it
            "Utpakking mislyktes, CRC-feil",             // nb
            "Uitpakken mislukt, CRC-fout",               // nl
            "Rozpakowywanie nie powiodło się, błąd CRC", // pl
            "A descompactação falhou. Erro de CRC",      // pt_BR
            "Dezarhivare nereuşită, eroare CRC",         // ro
            "Не удалось распаковать: ошибка CRC",        // ru
            "Neuspešno raspakivanje, CRC greška",        // sr
            "Uppackning misslyckades, CRC-fel",          // sv
            "Açma başarısız oldu, CRC hatası",           // tr
            "解压失败，CRC 错误",                        // zh_CN
        ],
    ),
    (
        "Unpacking failed, archive requires a password",
        &[
            "Rozbalení selhalo, archiv vyžaduje heslo",          // cs
            "Udpakning mislykkedes, arkivet kræver adgangskode", // da
            "Entpacken fehlgeschlagen. Archiv benötigt ein Passwort.", // de
            "Error al descomprimir; El archivo está protegido por contraseña", // es
            "Purkaminen epäonnistui, arkisto vaatii salasanan",  // fi
            "Échec de l'extraction, l'archive nécessite un mot de passe", // fr
            "פריקה נכשלה, ארכיון דורש סיסמה",                    // he
            "Estrazione fallita, l'archivio richiede una password", // it
            "Utpakking mislyktes, arkivet krever passord",       // nb
            "Uitpakken mislukt, archief vereist wachtwoord",     // nl
            "Rozpakowywanie nie powiodło się, archiwum wymaga podania hasła", // pl
            "A descompactação falhou. O arquivo exige uma senha", // pt_BR
            "Dezarhivare nereuşită, arhiva necesită o parolă",   // ro
            "Ошибка распаковки: архив защищён паролем",          // ru
            "Neuspešno raspakivanje, arhiva zahteva lozinku",    // sr
            "Uppackning misslyckades, arkivet kräver lösenord",  // sv
            "Açma başarısız oldu, arşiv bir parola gerektiriyor", // tr
            "解压失败，压缩文件需要密码",                        // zh_CN
        ],
    ),
    (
        "Unusable RAR file",
        &[
            "Nepoužitelný RAR soubor",        // cs
            "Ubrugelig RAR fil",              // da
            "RAR-Datei beschädigt",           // de
            "Archivo RAR inutilizable",       // es
            "Käyttökelvoton RAR arkisto",     // fi
            "Fichier RAR inutilisable",       // fr
            "קובץ RAR בלתי שמיש",             // he
            "File RAR inutilizzabile",        // it
            "Ubrukelig RAR-fil",              // nb
            "Onbruikbaar RAR-bestand",        // nl
            "Bezużyteczny plik RAR",          // pl
            "Arquivo RAR inutilizável",       // pt_BR
            "Fișier RAR ce poate fi folosit", // ro
            "Neupotrebljiva RAR datoteka",    // sr
            "Oanvändbar RAR-fil",             // sv
            "Kullanılamaz RAR dosyası",       // tr
            "无法使用的 RAR 文件",            // zh_CN
        ],
    ),
    (
        "Corrupt RAR file",
        &[
            "Porušený RAR soubor",        // cs
            "Ødelagt RAR fil",            // da
            "Defekte RAR Datei",          // de
            "Fichero RAR corrupto",       // es
            "Korruptoitunut RAR arkisto", // fi
            "Fichier RAR corrompu",       // fr
            "קובץ RAR פגום",              // he
            "File RAR corrotto",          // it
            "Beschadigd RAR-bestand",     // nl
            "Fișier RAR corupt",          // ro
            "Bozuk RAR dosyası",          // tr
            "损坏的 RAR 文件",            // zh_CN
        ],
    ),
    (
        "Aborted, encryption detected",
        &[
            "Ukončeno, detekováno šifrování",          // cs
            "Zrušeno, zjištěno šifrování",             // cs
            "Afbrudt, kryptering registreret",         // da
            "Abgebrochen, Verschlüsselung vorhanden",  // de
            "Abortado, detectamos cifrados",           // es
            "Peruutettu, salattu arkisto tunnistettu", // fi
            "Interrompu, cryptage détecté",            // fr
            "בוטל, הצפנה התגלתה",                      // he
            "Annullato, rilevata crittografia",        // it
            "Avbrutt, kryptering funnet",              // nb
            "Afgebroken, versleuteling ontdekt",       // nl
            "Przerwano, wykryto szyfrowanie",          // pl
            "Cancelado, criptografia detectada",       // pt_BR
            "Terminat, encriptare detectată",          // ro
            "Прервано, обнаружено шифрование",         // ru
            "Prekinuto, detektovana enkripcija",       // sr
            "Avbruten, kryptering detekterad.",        // sv
            "İptal edildi, şifreleme tespit edildi",   // tr
            "已中止，发现加密文件",                    // zh_CN
        ],
    ),
    (
        "Aborted, unwanted extension detected",
        &[
            "Přerušeno, nalezena neočekávaná připona",         // cs
            "Přerušeno, nalezena nežádoucí připona",           // cs
            "Afbrudt, uønsket extension fundet",               // da
            "Abgebrochen, unerwünschte Dateieindung gefunden", // de
            "Se interrumpió la acción porque se detectó una extensión no deseada", // es
            "Peruutettu, ei toivottu tiedostopääte havaittu",  // fi
            "Interrompu, extension indésirable détectée",      // fr
            "בוטל, סיומת בלתי רצויה התגלתה",                   // he
            "Annullato, rilevata estensione non desiderata",   // it
            "Avbryt, uønsket forlenging oppdaget",             // nb
            "Afgebroken, ongewenste extensie ontdekt",         // nl
            "Przerwano, wykryto niepożądane rozszerzenie",     // pl
            "Cancelado, extensão indesejada detectada",        // pt_BR
            "Oprit, extensii nedorite detectate",              // ro
            "Прервано, обнаружено нежелательное расширение",   // ru
            "Prekinuto, detektovana neželjena ekstenzija",     // sr
            "Avbruten, oönskad filändelse detekterad",         // sv
            "İptal edildi, istenmeyen uzantı tespit edildi",   // tr
            "已中止，侦测到不需要的扩展名",                    // zh_CN
        ],
    ),
    (
        "Duplicate NZB",
        &[
            "Duplikátní NZB",   // cs
            "Dublet NZB",       // da
            "Doppelte NZB",     // de
            "Duplicar NZB",     // es
            "Dupliquer NZB",    // fr
            "NZB כפול",         // he
            "NZB duplicato",    // it
            "Dubbele download", // nl
            "NZB duplicat",     // ro
            "Yinelenmiş NZB",   // tr
            "重复的 NZB 文件",  // zh_CN
        ],
    ),
    (
        "Pre-queue script marked job as failed",
        &[
            "Skript před zařazením do fronty označil úlohu jako neúspěšnou", // cs
            "Før-kø script job markeret som mislykkedet",                    // da
            "Das Vorwarteschlangen (pre-queue) Skript hat die Downloadaufgabe als gescheitert markiert", // de
            "La secuencia de comandos de la cola preestablecida ha marcado la tarea como fallida", // es
            "Le script de pré-file d'attente a marqué la tâche comme échouée", // fr
            "תסריט קדם־תור סומן כנכשל",                                        // he
            "Lo script pre-coda ha contrassegnato il processo come fallito",   // it
            "Wachtrij filter script heeft de download afgekeurd",              // nl
            "Scriptul pre-coadă a marcat sarcina ca nereușită",                // ro
            "Kuyruk öncesi betiği işi başarısız oldu olarak işaretlemiş",      // tr
            "预队列脚本将任务标记为失败的",                                    // zh_CN
        ],
    ),
];

/// SABnzbd's own machine is at fault: these must never match the list above.
#[cfg(test)]
pub(super) const LOCAL_FAILURES: &[Message] = &[
    (
        "Unpacking failed, write error or disk is full?",
        &[
            "Rozbalování selhalo, chyba zápisu nebo plný disk?", // cs
            "Udpakning mislykkedes, skrivefejl eller disken fuld?", // da
            "Entpacken fehlgeschlagen. Fehler beim Schreiben oder volle Festplatte?", // de
            "Error al descomprimir; ¿Error de escritura, o tal vez el disco está lleno?", // es
            "Purkaminen epäonnistui, kirjoitusvirhe tai levy täynnä?", // fi
            "Échec de l'extraction, erreur d'écriture ou espace disque insuffisant ?", // fr
            "פריקה נכשלה, שגיאת כתיבה או דיסק מלא?",             // he
            "Estrazione fallita, errore di scrittura o disco pieno?", // it
            "Utpakking mislyktes, skrivefeil eller er disken full?", // nb
            "Uitpakken mislukt,  schrijffout of schijf vol?",    // nl
            "Rozpakowywanie nie powiodło się, błąd zapisu lub zapełniony dysk?", // pl
            "A descompactação falhou. Erro de escrita ou disco cheio?", // pt_BR
            "Dezarhivare nereuşită, eroare scriere sau disc plin?", // ro
            "Не удалось распаковать: ошибка записи или на диске нет места?", // ru
            "Neuspašno raspakivanje, greška u pisanju ili je disk pun?", // sr
            "Uppackning misslyckades, skrivfel eller disken full?", // sv
            "Açma başarısız oldu, yazma hatası mı yoksa disk doldu mu?", // tr
            "解压失败，写入出错或磁盘已满?",                     // zh_CN
        ],
    ),
    (
        "Unpacking failed, disk full",
        &[
            "Rozbalení se nezdařilo, disk je plný",   // cs
            "Udpakning mislykkedes, disken er fuld",  // da
            "Fehler beim Entpacken: Festplatte voll", // de
            "Error al descomprimir, disco lleno",     // es
            "Échec de l'extraction, disque plein",    // fr
            "פריקה נכשלה, דיסק מלא",                  // he
            "Estrazione fallita, disco pieno",        // it
            "Uitpakken mislukt, de schijf is vol",    // nl
            "Açma başarısız oldu, disk dolu",         // tr
            "解压失败，磁盘已满",                     // zh_CN
        ],
    ),
    (
        "Repairing failed, Disk full",
        &[
            "Oprava selhala, Plný disk",                 // cs
            "Reparation mislykkedes, Disk fuld",         // da
            "Reparatur fehlgeschlagen. Festplatte voll", // de
            "La reparación ha fallado, Disco lleno",     // es
            "Korjaus epäonnistui, Levy täynnä",          // fi
            "Échec de la réparation, Disque plein",      // fr
            "תיקון נכשל, דיסק מלא",                      // he
            "Riparazione fallita, Disco pieno",          // it
            "Reparasjon mislyktes, Harddisken er full",  // nb
            "Reparatie mislukt, Schijf is vol",          // nl
            "Naprawa nie powiodła się, Dysk pełny",      // pl
            "Reparação falhou, Disco cheio",             // pt_BR
            "Reparare nereuşită, Disc plin",             // ro
            "Не удалось исправить: Disk full",           // ru
            "Neuspešna popravka, Диск је пун",           // sr
            "Reparation misslyckades, Disken är full",   // sv
            "Tamir başarısız oldu, Disk dolu",           // tr
            "修复失败，磁盘空间已满",                    // zh_CN
        ],
    ),
    (
        "Post-processing was aborted",
        &[
            "Následné zpracování bylo přerušeno",     // cs
            "Efterbehandling blev afbrudt",           // da
            "Nachbearbeitung wurde abgebrochen",      // de
            "Se canceló el posprocesado",             // es
            "Le post-traitement a été interrompu",    // fr
            "בתר־עיבוד בוטל",                         // he
            "La post-elaborazione è stata annullata", // it
            "Nabewerking is afgebroken",              // nl
            "Post-procesarea a fost întreruptă",      // ro
            "Post Processing iptal edildi",           // tr
            "后处理已中止",                           // zh_CN
        ],
    ),
    (
        "Failed to move files",
        &[
            "Nezdařilo se přesunout soubory",      // cs
            "Kunne ikke flytte filer",             // da
            "Dateien verschieben fehlgeschlagen",  // de
            "Error al mover ficheros",             // es
            "Tiedostojen siirto epäonnistui",      // fi
            "Impossible de déplacer les fichiers", // fr
            "נכשל בהעברת קבצים",                   // he
            "כישלון בהעברת קבצים",                 // he
            "Spostamento dei file fallito",        // it
            "Klarte ikke å flytte filer",          // nb
            "Verplaatsen van bestanden mislukt",   // nl
            "Nie udało się przenieść plików",      // pl
            "Falha ao mover arquivos",             // pt_BR
            "Nu am putu muta fişier",              // ro
            "Не удалось переместить файлы",        // ru
            "Неуспешно премештање датотека",       // sr
            "Misslyckades med att flytta filer",   // sv
            "Dosyaların taşınması başarısız oldu", // tr
            "移动文件失败",                        // zh_CN
        ],
    ),
];
