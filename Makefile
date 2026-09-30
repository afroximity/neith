.PHONY: init up sample status pause resume down test check
init:
	./scripts/init.sh
up: init
	docker compose up -d --build --wait
sample:
	docker compose exec -T neith machinectl inject patterns/manual-observation/event.json
status:
	docker compose exec -T neith machinectl status
pause:
	docker compose exec -T neith machinectl pause
resume:
	docker compose exec -T neith machinectl resume
down:
	docker compose down
test:
	docker build --target tests -t neith-m0-tests .
check:
	docker build --target checks -t neith-m0-checks .
