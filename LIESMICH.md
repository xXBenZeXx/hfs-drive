# HFS Drive

Öffnet Laufwerke mit dem Mac-Format Mac OS Extended (HFS+) unter Windows. Sie erscheinen im Explorer mit einem eigenen Laufwerksbuchstaben, wie jedes andere Laufwerk.

## Installieren

`HFS-Drive-Setup` starten. Nötig ist ein 64-Bit-PC mit Windows 10 (Version 1809) oder Windows 11. Das Setup installiert auch WinFsp, auf dem HFS Drive aufbaut.

Das Setup hat keine digitale Signatur. Windows zeigt deshalb vielleicht „Der Computer wurde durch Windows geschützt“. Dann auf „Weitere Informationen“ und „Trotzdem ausführen“ klicken.

## Verwenden

1. Das Laufwerk anschließen. Nach ein paar Sekunden hat es einen Laufwerksbuchstaben, und Dateien lassen sich davon kopieren.
2. Zuerst lässt sich auf dem Laufwerk nichts ändern. Um das zu erlauben, auf das Symbol von HFS Drive neben der Uhr klicken und „Schreiben erlauben“ wählen. Das bleibt für dieses Laufwerk gespeichert.
3. Das Laufwerk vor dem Abziehen auswerfen. Dazu auf das Symbol neben der Uhr klicken und „Auswerfen“ wählen.

Ist das Symbol nicht zu sehen, auf den kleinen Pfeil neben der Uhr klicken oder HFS Drive im Startmenü öffnen.

## Was sich öffnen lässt

Mac OS Extended mit und ohne Journal, mit und ohne Unterscheidung von Groß- und Kleinschreibung.

Nicht öffnen lassen sich APFS, mit FileVault verschlüsselte Laufwerke, Fusion Drives, RAID-Verbünde und das alte Format HFS aus der Zeit vor Mac OS Extended. HFS Drive sagt das, wenn so ein Laufwerk angeschlossen wird.

## Gut zu wissen

- Gelöschte Dateien landen nicht im Papierkorb.
- Nur Administratoren können Schreiben auf eingebauten Festplatten erlauben und den Namen eines Laufwerks ändern.
- Hat ein Laufwerk Fehler oder wurde es nicht richtig ausgeworfen, öffnet HFS Drive es vielleicht nur zum Lesen. Das Symbol neben der Uhr zeigt den Grund.
- Backups von Time Machine lassen sich lesen, aber nicht ändern.
- Zeichen, die Windows in Namen nicht erlaubt, erscheinen als ähnliche breite Zeichen, zum Beispiel ？ für ?. Auf dem Laufwerk bleiben die Namen gleich.
- Windows sieht nur den normalen Inhalt einer Datei. Manche alten Mac-Dateien, zum Beispiel Schriften und Clippings, haben ihren Inhalt in einem zweiten Teil, dem Ressourcenzweig. Dieser Teil wird nicht kopiert.
- Besitzer und Zugriffsrechte vom Mac haben keine Wirkung.
- Verknüpfungen auf Ordner erscheinen als kleine Textdateien, in denen das Ziel steht.
- Dateien, die macOS komprimiert hat, lassen sich normal lesen. Nur das Verfahren LZBITMAP fehlt.

## Befehlszeile

`hfsdrive.exe` liegt in `C:\Program Files\HFS Drive`.

```
hfsdrive list                zeigt alle Mac-Laufwerke
hfsdrive eject E:            wirft ein Laufwerk aus
hfsdrive write E: on         erlaubt Schreiben (oder: off)
hfsdrive mount ABBILD E:     öffnet ein Datenträgerabbild zum Lesen, bis es ausgeworfen wird
```

## Wenn etwas nicht klappt

Die Protokolldatei ist `C:\Program Files\HFS Drive\log.txt`. Unter „Info über HFS Drive“ gibt es einen Link dazu.

HFS Drive lässt sich in den Windows-Einstellungen unter „Apps“ entfernen. WinFsp bleibt dabei erhalten, weil andere Programme es vielleicht verwenden. Es lässt sich an derselben Stelle entfernen.

## Lizenz

HFS Drive steht unter der MIT-Lizenz, siehe `LICENSE.txt`. Die Lizenzen der Bibliotheken stehen in `THIRD-PARTY.txt`.

HFS Drive verwendet WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos, https://github.com/winfsp/winfsp
