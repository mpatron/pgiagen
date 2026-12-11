# Prompt

Bonjour, là je vais te poser un question un peu hardu.

## Contexte

J'ai la base d'exemple dvdrental sous postgresql. La base est accèssible depuis mon poste de travail avec :

~~~bash
PGPASSWORD=$(kubectl get secret --namespace dvdrental dvdrentaldb-app-secret -o jsonpath="{.data.password}" | base64 -d) psql -h postgresql.ssg-data.fr -p 5432 -U $(kubectl get secret --namespace dvdrental dvdrentaldb-app-secret -o jsonpath="{.data.username}" | base64 -d) -d dvdrentaldb
~~~

Son dump n'est pas volumineux, il fait 2.8Mo :

~~~bash
python-3.14) mickael@deborah:~/Documents/formationdataovh$ ls -lah ~/tmp/dvdrental.tar
-rw-r--r--. 1 mickael mickael 2,8M 12 mai    2019 /home/mickael/tmp/dvdrental.tar
~~~

## Objectif

Je voudrais faire un programme en language rust qui augmente le volume de donnée à partir de ce qui se trouve dans la base d'exemple dvdrental et qu'il gère soit une nouvelle base soit un fichier SQL d'un volume mis en paramètre.
Il faut que les contraintes d'intégrité de la base soit conservé, il est donc interdit de modifier le DDL. Seul des données dans les tables doivent être ajouter.
La commande de lancement du programme pourrait être par exemple:

~~~bash
pgiagen --size 200Mo --host postgresql.ssg-data.fr --port 5432 --username $(kubectl get secret --namespace dvdrental dvdrentaldb-app-secret -o jsonpath="{.data.username}" | base64 -d) --password $(kubectl get secret --namespace dvdrental dvdrentaldb-app-secret -o jsonpath="{.data.password}" | base64 -d) --database dvdrentaldb > monfichier200Mo.sql 
~~~

## Outillage

Je veux utiliser le language rust à jour, soit de version:

~~~bash
mickael@deborah:~$ rustc --version
rustc 1.100.1 (20ddd0171 2026-11-25)
~~~

J'aimerai utiliser ma session Copilot s'il faut un LLM.

Source ==>
[https://copilot.cloud.microsoft/chat/share/eyJzaGFyZUlkIjoiYzdjNGY0YTctMzExYy00NmRlLWI0NTAtZGIwMWFkOGM0ZWU3IiwiY29udmVyc2F0aW9uSWQiOiJhYjNjNjUwNi1mMmZhLTRkYWYtODI4My1kNTEyMDRlNTExMjQifQ%3D%3D](https://copilot.cloud.microsoft/chat/share/eyJzaGFyZUlkIjoiYzdjNGY0YTctMzExYy00NmRlLWI0NTAtZGIwMWFkOGM0ZWU3IiwiY29udmVyc2F0aW9uSWQiOiJhYjNjNjUwNi1mMmZhLTRkYWYtODI4My1kNTEyMDRlNTExMjQifQ%3D%3D)
