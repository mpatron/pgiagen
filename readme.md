# pgiagen

`pgiagen` lit les données d'une base PostgreSQL et écrit un script SQL composé
uniquement d'`INSERT`, afin d'augmenter la taille d'un jeu de données existant.
La base source n'est pas modifiée. Le script est destiné à une copie de cette
base, avec le même schéma et les mêmes données initiales : les clés étrangères
des lignes dupliquées continuent ainsi de référencer des lignes existantes.

## Utilisation

```bash
export PGPASSWORD="$(kubectl get secret --namespace dvdrental dvdrentaldb-app-secret \
  -o jsonpath='{.data.password}' | base64 -d)"

kubectl -n dvdrental get secret dvdrentaldb-ca \
  -o jsonpath='{.data.ca\.crt}' \
  | base64 --decode > /tmp/dvdrental-ca.pem

cargo run --release -- \
  --size 200Mo \
  --host postgresql.ssg-data.fr \
  --port 5432 \
  --username "$(kubectl get secret --namespace dvdrental dvdrentaldb-app-secret \
    -o jsonpath='{.data.username}' | base64 -d)" \
  --database dvdrentaldb \
  --ssl-root-cert /tmp/dvdrental-ca.pem \
  --ssl-hostname dvdrentaldb-rw \
  > monfichier200Mo.sql

cargo run --release -- \
  --size 1Go \
  --host postgresql.ssg-data.fr \
  --port 5432 \
  --username "$(kubectl get secret --namespace dvdrental dvdrentaldb-app-secret \
    -o jsonpath='{.data.username}' | base64 -d)" \
  --database dvdrentaldb \
  --ssl-root-cert /tmp/dvdrental-ca.pem \
  --ssl-hostname dvdrentaldb-rw \
  > monfichier1Go.sql

PGPASSWORD=$(kubectl get secret --namespace dvdrental dvdrentaldb-app-secret -o jsonpath="{.data.password}" | base64 -d) psql -h postgresql.ssg-data.fr -p 5432 -U $(kubectl get secret --namespace dvdrental dvdrentaldb-app-secret -o jsonpath="{.data.username}" | base64 -d) -d dvdrentaldb < monfichier1Go.sql
```

Le fichier produit fait exactement la taille demandée. `Mo` et `MB` utilisent
des unités décimales (`1 Mo = 1 000 000 octets`); `MiB` utilise des unités
binaires (`1 MiB = 1 048 576 octets`). Les unités `B`, `ko`, `Go`, `Kio` et
leurs équivalents anglais sont également acceptées. Un commentaire SQL
inoffensif complète le fichier si nécessaire pour atteindre exactement la
taille cible.

On peut aussi fournir le mot de passe via `--password` ou écrire directement
dans un chemin avec `--output chemin.sql`. La connexion PostgreSQL utilise TLS
avec validation du certificat du serveur. Si le serveur utilise une autorité
de certification privée, fournir son certificat PEM de confiance avec
`--ssl-root-cert` ou la variable `PGSSLROOTCERT`. Obtenir ce certificat auprès
de l'administrateur de la base. Si le nom DNS du certificat diffère du nom
public utilisé pour la connexion, fournir le nom DNS du certificat avec
`--ssl-hostname`. Le programme résout alors `--host` pour joindre l'adresse IP
publique, tout en vérifiant le certificat pour ce nom DNS. La validation TLS
n'est pas désactivée.

## Limites de la première version

- Le programme ne crée pas de base cible et n'émet aucun DDL. Les données SQL
  doivent être appliquées à une base déjà initialisée avec le même schéma et
  les lignes sources nécessaires aux clés étrangères.
- Les colonnes identity, générées et séquencées (`serial`) sont omises afin
  que PostgreSQL crée de nouvelles clés.
- Les tables ayant un index unique non généré, un index partiel/expression, une
  contrainte d'exclusion ou aucune ligne source sont ignorées. La raison est
  affichée sur stderr; le programme échoue si aucune table ne peut être
  dupliquée.
- Les lignes répétées gardent leurs valeurs non générées, y compris les clés
  étrangères. Le script ne modifie donc pas les contraintes, mais n'invente
  pas de nouvelles relations entre lignes.
- La taille est celle du script SQL, pas celle que les données occuperont
  après exécution dans PostgreSQL.

Les paramètres de connexion `PGHOST`, `PGPORT`, `PGUSER`, `PGPASSWORD`,
`PGDATABASE` et `PGSSLROOTCERT` peuvent aussi être utilisés via l'environnement.

## Développement

```bash
cargo test
cargo run -- --help
```

```bash
kubectl -n dvdrental get secret dvdrentaldb-ca \
  -o jsonpath='{.data.ca\.crt}' \
  | base64 --decode > /tmp/dvdrental-ca.pem

cargo run --release -- \
  --size 1Go \
  --host postgresql.ssg-data.fr \
  --port 5432 \
  --username "$(kubectl get secret --namespace dvdrental dvdrentaldb-app-secret \
    -o jsonpath='{.data.username}' | base64 -d)" \
  --database dvdrentaldb \
  --ssl-root-cert /tmp/dvdrental-ca.pem \
  --ssl-hostname dvdrentaldb-rw \
  > monfichier1Go.sql

PGPASSWORD=$(kubectl get secret --namespace dvdrental dvdrentaldb-app-secret -o jsonpath="{.data.password}" | base64 -d) psql -h postgresql.ssg-data.fr -p 5432 -U $(kubectl get secret --namespace dvdrental dvdrentaldb-app-secret -o jsonpath="{.data.username}" | base64 -d) -d dvdrentaldb < monfichier1Go.sql
```
