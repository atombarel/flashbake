FROM python:3.12-slim AS deps
RUN --mount=type=cache,target=/root/.cache/pip pip install --no-compile --target=/deps \
    sqlmodel==0.0.22 httpx==0.28.1 starlette==0.45.3 pydantic==2.10.6 typing-extensions==4.14.1
FROM python:3.12-slim
COPY --from=deps /deps /opt
COPY fastapi /opt/fastapi
COPY docs_src/sql_databases/tutorial001.py /opt/service.py
ENV PYTHONPATH=/opt
WORKDIR /tmp
USER 1001:1001
CMD ["python","-c","from service import app; from fastapi.testclient import TestClient; c=TestClient(app).__enter__(); data=c.post('/heroes/',json={'name':'Ada','secret_name':'A'}).json(); url='/heroes/'+str(data['id']); assert c.get(url).json()['name']=='Ada'; assert c.delete(url).json()['ok']; assert c.get(url).status_code==404; print('crud verified')"]
