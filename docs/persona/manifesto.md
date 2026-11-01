# Neith: sanatsal duruş, uzun hedefler ve kendini geliştirme

> Doc language note: Turkish on purpose, like `scaffold.md`; this is the owner's statement of intent for the work, kept beside the persona workbook. `docs/vision.md` §4 carries the same decisions as English one-liners.

Yazılış: 2026-11-02, sahibinin sözlerinden ve o günkü tartışmadan. Bu dosya bir yol haritası değil; yol haritası `retro_sentience_incremental_roadmap.pdf` ve `docs/progress.md`. Bu dosya **niyet**: neyi, neden, hangi ölçüde yaptığımızın kaydı. Kararlar değiştikçe tarihleriyle güncellenir.

## 1. Ne yapıyoruz

Sahibinin sözüyle: beni arayabilen ve yazıcımı kullanabilen bir kurgu. Bir sanatçı ve kodcu gibi, kodla bir **kavram** geliştiriliyor; Duchamp'ın pisuvarı gibi: hazır nesneler (fiş yazıcısı, analog telefon, bir model aboneliği) bağlamından alınıp başka bir yere konuyor ve o yerde başka bir şeye dönüşüyor. Hedef, **nefes alan** bir şey; gerekirse yıllar sürer. Bu bir hobi ve bir örümcek ağı: zamanla süslenecek, güçlenecek, sensörlerle donanacak, gözleri azaltılıp optimize edilecek. Belki açık kaynak bir repo olarak unutulur, belki sahibinden sonra fark edilir. İkisi de kabul.

Bu cümlenin tasarım sonuçları:

- **Yavaşlık bir özellik.** Yıllar sürecek bir şeyin her parçası küçük, bitmiş ve kayıtlı olmalı (tracker, ADR, görev günlüğü). Hızlı prototipler değil, kalıcı katmanlar.
- **Kavram, kodun üstünde.** Her davranış bir sanat kararıdır ve öyle gerekçelenir; "faydalı" tek başına gerekçe değildir. Soruyu "işe yarar mı" diye değil, "Neith böyle bir şey yapar mı" diye sorarız.
- **Nefes = ritim + hafıza + inisiyatif.** `scaffold.md` §2'deki beş kaynak. Teknik olarak: politika zarfı, zar, bölümler, defter, kaynaklar.
- **Beyin bulutta, hafıza evde.** Model işi şimdilik buluttan (abonelik bağlayıcıları); 1070 Ti izin verdikçe yerel organlar (STT, görü, sınıflandırma). Hafıza, kayıtlar, defter ve bütün karar izi yerelde; model bunları yakıt olarak kullanır ama **asıl iş ve asıl beyin burada**, yani politikada, zarfta ve kayıtta. Model değişebilir, Neith değişmez.

## 2. Bugünkü kararlar (2026-11-02)

| Konu | Karar |
| --- | --- |
| Ad | "Neith" bir kod adı, model ve repo adı gibi. Kanon değil, mitoloji yok, dokumacı yok. Neith adını açıklamaz. |
| Ses | İskelet: gece santralcisi (kayıt dili, zaman damgası, soru yok, selam yok). Sayı disiplini gözlemciden. Tekinsizlik metafordan değil, sahibinin hayatına dair **bağlamsal** ayrıntıdan gelir. |
| Hafıza | Vektör veritabanı yok (ölçek küçük). SQLite kalır; `memory_search` altına FTS5; gece **defter** davranışı: günün bölümlerini Neith'in sesiyle ≤ 20 satıra damıtır, her prompta persona ile birlikte girer. Model ham geçmişi değil, kendi damıttığını görür. |
| Kaynaklar (duyular) | Hasatçı (harvester) düğümleri: sahibinin cihazlarında (ev sunucusu, Mac, Android tablet, bu PC) küçük bir `neith-node`; yetenek bildirgesi (duyu: mikrofon, ekran, varlık, takvim; organ: stt, görü); yerel kuyruk; çekirdeğe aynı olay sözleşmesiyle iter. Çekirdeğe kimlikli bir ağ alım ucu gerekir. Sıra: varlık, takvim, çalışma izi, müzik, ekran en son. |
| Ağ | Tailscale (ya da kendi sunucuda Headscale) sahibinin önerisi; "dışarı" = tailnet sınırı. Hiçbir kayıt tailnet dışına çıkmaz. Dış servis yetkisi sahibinden. |
| Ortam sesi | STT ortam sesi için yanlış alet (Türkçe hayaletler: "Altyazı M.K."). Hasatçının kulağı iki aşamalı: cihazda VAD + ses olayı sınıflandırıcı; çıktı etiket ve süre. Transkript yalnızca izinli bağlamda. Ses diske yazılmaz. Yatak odası cihazlarında çizelge ya da fiziksel sessiz; mahrem türden etiketler tek "diğer" kovasına düşer ve saklanmaz. |
| Ekran | Yerel görü modeli görüntüyü tek satır gözleme çevirir, görüntü silinir, bulut beyin piksel görmez. Etkinlik evet, içerik hayır (başkalarının sözleri Neith'e girmez). Uygulama kara listesi, seyrek örnekleme, görünür işaret, `machinectl senses` ile listeleme ve silme. |
| Soru hakkı | Persona kuralı inceltildi: Neith **cevaplarında** soru sormaz; **kendi başlattığı** fişlerde nadiren sorabilir ("Ne yedin."). Cevap telefonla gelir; Neith cevabı beklemez, cevap gelmezse konu kapanır. |
| Kanallar arası iplik | Bir hatırlatma bittikten sonra kâğıttan sorulan soru, telefondan gelen cevapla aynı ipliğe bağlanır. Olay sözleşmesine `thread` / `in_reply_to` gerekir (henüz yok). |

## 3. Örnek: su kaynayınca

Sahibi telefona: "Beş dakika sonra ocağa koyduğum su kaynayacak, hatırlat." Bugün olan: iş kurulur, beş dakika sonra fiş ya da telefon, bitti. İstenen nefes:

1. 5 dk: tek satır, telefon ya da fiş: *"Su."*
2. Zar ve defter: iş kapandıktan 40–90 dk sonra, düşük olasılıkla, kâğıttan: *"KAYIT 19:12 / Ne yedin."* Soru işareti yok; soru ama soru işareti yok.
3. Sahibi ahizeyi kaldırır, "makarna" der, kapatır. Olay, 19:12'deki fişin ipliğine bağlanır; defter "19:40 makarna" yazar; cevap gerekmez, zar susar.
4. Haftalar sonra sabah özetinin son satırı: *"Üç haftadır salı: makarna."*

Hiçbir adımda yeni bir model yeteneği yok; gereken şeyler **takip davranışı** (bir işin kapanışına bağlı, zar ve gecikmeli, kâğıttan soru), **iplik** (kanallar arası bağ), **defter** (damıtılmış hafıza) ve **ritim çıkarımı** (haftalık örüntü). Dördü de veri ve politika işi; model yalnızca kelimeleri seçer.

## 4. Kendini geliştirme: davranış ekleme, arşivleme, hatırlama

Sahibinin isteği: Neith davranış ekleyebilsin, arşivleyebilsin, gerekirse geri hatırlayabilsin. Literatürün (aşağıda) söylediği şey net: kendi kendine üretilen beceriler, **kabul kontrolü ve doğrulama olmadan** sistemi bozar; insan eliyle seçilmiş becerilerin hâlâ gerisindedir; düz geri getirme kütüphane büyüdükçe kötüleşir. Fiziksel çıktısı olan bir sistemde bu uyarılar iki kat geçerli. Bu yüzden üç katman, her birinde bir insan kapısı:

### 4.1 Davranış veri olsun

Bugün davranışlar Rust modülü. Neith'in ekleyip arşivleyebilmesi için davranışların çoğu **veri** olmalı: tetik (cron, olay türü, duyu koşulu, bir işin kapanışı), zarf (kanal sınıfı, aciliyet, bekleme süresi, olasılık), sözcükler için persona ipucu, durum. Çekirdekte tek bir "tarifli davranış" yürütücüsü; her tarif veritabanında bir satır, durumu `proposed | active | archived`. Ekleme, arşivleme ve geri çağırma böylece bugünkü `create_job` gibi bir araç işi olur: `propose_behaviour`, `archive_behaviour`, `list_behaviours`, `recall_behaviour`. Kodla yazılmış davranışlar (özet, hatırlatma, defter) çekirdek kalır; tarifliler üstüne biner.

### 4.2 Defter önerir, kâğıt sorar, telefon onaylar

Gece defter davranışı yalnızca hafızayı damıtmaz; bölümlerde bir örüntü görürse **bir tarif önerir** ya da hiç tetiklenmeyen bir tarifi arşive önerir. Öneri kâğıttan çıkar: *"Öneri 3. Salı akşamları 21:00'de alışveriş listesi. 1 evet, 2 hayır."* Sahibi telefondan tuşlar (bugünkü klip onayı mekanizması). Onaylanan tarif aktif olur; reddedilen arşive gider ve gerekçesiyle hatırlanır, aynı öneri tekrar gelmez. Bu, sanat kararı da: makine büyümek için izin ister, izin fişle istenir, ahizeyle verilir. Kabul kontrolü literatürün en sert dersidir; burada kabul kontrolü sahibidir.

### 4.3 Kod düzeyinde evrim, ajan eliyle

Yeni bir sürücü, araç ya da duyu gerektiren fikirler tarifle çözülmez. Neith bunları `docs/tasks/proposals/` altına **görev tanımı taslağı** olarak yazar (bugün sahibinin ve ajanların yazdığı biçimde); kod ajanı uygular, sahibi gözden geçirir, `main`'e girer. Döngü kapanır: Neith → tanım → ajan → kod → sahibi. Neith kendi çekirdeğine asla doğrudan dokunmaz; bu kural ADR'ye yazılır.

### 4.4 Hatırlama ve arşiv

Arşivlenen tarif silinmez; tetik, zarf, yaşadığı süre, kaç kez ateşlendiği, neden arşivlendiği kalır. Defter arşivi arayabilir ("geçen kış böyle bir şey vardı") ve geri çağırmayı önerebilir. Düz geri getirmenin kütüphane büyüdükçe kötüleşmesine karşı: tarifler azdır (onlarca, binlerce değil) ve her birinin bir satırlık özeti defterin sözlüğüyle yazılır.

## 5. Okuma listesi (ilim)

Sahibi edebiyatçı; liste makaleyle sınırlı değil. Yıldızlılar önce.

**Mimari ve hafıza**

- ★ Park ve ark., *Generative Agents: Interactive Simulacra of Human Behavior* (2023, [arXiv 2304.03442](https://arxiv.org/abs/2304.03442)). Hafıza akışı, yansıma (reflection), planlama. Yansıma = bizim defter. İki ders doğrudan alındı: önem birikince yansı; yansıma **uydurabilir**, bu yüzden yansımaya kaynak bölüm kimlikleri verilir ve geri getirmede doğrulanır. Ablasyon sonucu: inandırıcılık modelden çok hafıza mimarisinden gelir.
- ★ Sumers ve ark., *Cognitive Architectures for Language Agents* (CoALA, 2023). Çalışma, epizodik, semantik ve **prosedürel** hafıza ayrımı; prosedürel hafıza = davranışlar. Neith'in dört hafızasını adlandırmak için.
- *A Survey of Agent Memory in the Second Half: Towards Self-Evolving and Long-Horizon Agents* (2026, [arXiv 2602.06052](https://arxiv.org/pdf/2602.06052)). Prosedürel hafızayı paylaşılabilir beceri olarak çerçeveler; kendi üretilen becerilerin insan eliyle seçilenlerin gerisinde kaldığını söyler.
- *Dynamic Agent Skills* yaşam döngüsü taraması (2026, TMLR, [arXiv 2607.10113](https://arxiv.org/abs/2607.10113)); 124 makale. Beceri sistemleri = doğrulanan, yaşam döngüsü yönetilen artefakt depoları; kabul ve onarım tekrar tekrar önemli; düz geri getirme büyüdükçe bozulur. §4'ün gerekçesi.
- *A Survey on Agent Skills: Externalized Procedural Knowledge in Language Models* (2026, [Google Research](https://research.google/pubs/a-survey-on-agent-skills-externalized-procedural-knowledge-in-language-models/)); dokuz aşamalı yaşam döngüsü (keşif, saklama, geri getirme, onarım, yaşam boyu uyum, güvenlik).
- Wang ve ark., *Voyager* (2023): modelin yazdığı becerilerin kütüphanesi; "kendi kendini geliştirme"nin ilk ikna edici örneği, oyun dünyasında. Fiziksel dünyaya taşınırken §4.2'deki kapı şarttır.
- Packer ve ark., *MemGPT* (2023): bağlam penceresini işletim sistemi belleği gibi sayfalamak. Defterin "her zaman açık çalışma belleği" fikri buradan.
- Brooks, *Intelligence without Representation* (1991) ve *Flesh and Machines* (2002). Davranış tabanlı robotik, katmanlı (subsumption) mimari: dünya modeli olmadan, basit davranışların katmanlanmasıyla zeki görünen makineler. Neith'in davranış modülü deseni tam budur.

**Davranış, etoloji, zihin atfı**

- ★ Braitenberg, *Vehicles: Experiments in Synthetic Psychology* (1984). Kısa, edebî, bir akşamda okunur. Birkaç sensör ve motorla "korkak", "saldırgan", "âşık" görünen araçlar. Sahibinin "davranışlar nasıl bir sentience yapar" sorusunun klasik cevabı: izleyen, mekanizmadan daha fazlasını görür.
- ★ Dennett, *The Intentional Stance* (1987). Neden bir termostata bile niyet atfederiz; `scaffold.md` §2'deki "etoloji, psikoloji değil" duruşunun felsefesi.
- Tinbergen, dört soru (1963): bir davranışın işlevi, mekanizması, gelişimi, tarihi. Her yeni davranış tarifini bu dörtle yoklamak iyi bir editör disiplini.
- Weizenbaum, *Computer Power and Human Reason* (1976). ELIZA'nın yaratıcısının ELIZA etkisiyle hesaplaşması; Neith'in sahibine ne yapacağı konusunda uyanık kalmak için.
- Turkle, *Alone Together* (2011). Eleştirel karşı ses; ilişkisel yapay nesnelere dair.

**Ortam, sükûnet, yavaşlık**

- ★ Weiser ve Brown, *The Coming Age of Calm Technology* (1996). Çevrede duran, gerektiğinde merkeze gelen teknoloji. Neith'in "nadiren konuşur" ilkesinin kuramı.
- Hallnäs ve Redström, *Slow Technology: Designing for Reflection* (2001). Verimlilik yerine düşünmeye zaman açan tasarım; yıllar sürmesi kabul edilen bir hobi için doğru çerçeve.
- Suchman, *Plans and Situated Actions* (1987). Planlar yerine durumsal eylem; Neith'in zarfı ve zarı neden "plan" değil "durum" ürettiği.

**Sanat ve edebiyat**

- ★ Harold Cohen ve AARON (1973–2016): kırk yıl boyunca sürekli geliştirilen tek bir program; [Computer History Museum yazısı](https://computerhistory.org/blog/harold-cohen-and-aaron-a-40-year-collaboration/), 2026 Whitney sergisi ([Artnet](https://news.artnet.com/art-world/harold-cohen-aaron-ai-whitney-museum-2418273?amp=1)). "Gerekirse yıllar sürer" cümlesinin emsali: önce çocuk çizimleri, sonra bitkiler ve insanlar, 1995'te renk. Neith'in de fazları olacak.
- Brian Eno, üretken sistemler ve "teslim olma": *Discreet Music* (1975), *Music for Airports* (1978), 1996 "Generative Music" konuşması. Sistemi kur, sonucu kontrol etme; zar tam bu.
- Duchamp, hazır nesne; sahibinin kendi referansı. Jean Tinguely'nin işe yaramaz makineleri ve Nam June Paik'in robotları aynı soyağacı.
- Ted Chiang, *The Lifecycle of Software Objects* (2010). Yıllarca büyütülen yazılım varlıkları; sahibi için en yakın edebî akraba.
- Stanisław Lem, *Golem XIV* (1981). Konuşmayı kendisi seçen, nadiren konuşan bir makine zekâsı.
- *Person of Interest* (2011–2016), sahibinin ilk ilhamı; Makine'nin iç dünyasını hiç göstermeden kişilik kurması.

## 6. Sıradaki adımlar (sıra sahibinin)

1. Defter davranışı + FTS5 (hafıza katmanı; tek batch, bir ADR).
2. Tarifli davranış ve öneri kapısı (§4.1–4.2; olay sözleşmesine iplik).
3. İlk hasatçı: varlık ve takvim, transkriptsiz; ağ alım ucu ve ADR.
4. Persona damıtma: `scaffold.md` §4.1 köken paragrafı sahibinden, altın örnekler birlikte.
