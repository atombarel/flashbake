FROM python:3.12-slim AS build
WORKDIR /src
COPY . .
ENV PYTHONDONTWRITEBYTECODE=1
RUN --mount=type=cache,target=/root/.cache/pip pip install --no-compile flask==3.1.0 pytest==8.3.5
RUN cd examples/tutorial && PYTHONPATH=/src/src python -m pytest -q
FROM python:3.12-slim
COPY --from=build /usr/local/lib/python3.12/site-packages/ /usr/local/lib/python3.12/site-packages/
COPY src/flask /opt/flask
COPY examples/tutorial/flaskr /opt/flaskr
ENV PYTHONPATH=/opt
USER 1001:1001
WORKDIR /tmp
CMD ["python","-c","from flaskr import create_app,db; a=create_app({'DATABASE':'/tmp/data.db'}); ctx=a.app_context(); ctx.push(); db.init_db(); c=a.test_client(); assert c.post('/auth/register',data={'username':'sam','password':'test'}).status_code==302; assert c.post('/auth/login',data={'username':'sam','password':'test'}).status_code==302; c.post('/create',data={'title':'Build journal','body':'Day one'}); assert b'Build journal' in c.get('/').data; print('published')"]
