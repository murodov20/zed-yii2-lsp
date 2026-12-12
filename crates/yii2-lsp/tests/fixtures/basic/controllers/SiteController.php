<?php

namespace app\controllers;

use Yii;
use app\models\ContactForm;
use app\models\Post;
use yii\helpers\Url;
use yii\web\Controller;

class SiteController extends Controller
{
    public function behaviors()
    {
        return [
            'access' => [
                'class' => \yii\filters\AccessControl::class,
                'only' => ['about'],
                'rules' => [
                    ['allow' => true, 'roles' => ['@', 'admin']],
                ],
            ],
        ];
    }

    public function actions()
    {
        return [
            'error' => ['class' => 'yii\web\ErrorAction'],
        ];
    }

    public function actionIndex()
    {
        $value = Yii::$app->settings->get('title');
        Yii::$app->cache->set('k', $value);
        return $this->render('index');
    }

    public function actionAbout()
    {
        $email = Yii::$app->params['adminEmail'];
        $canEdit = Yii::$app->user->can('updatePost');
        $post = Post::findOne(['slug' => 'about']);
        return $this->render('about', ['post' => $post, 'email' => $email]);
    }

    public function actionContact()
    {
        $model = new ContactForm();
        if ($model->load(Yii::$app->request->post()) && $model->validate()) {
            return $this->redirect(['site/index']);
        }
        return $this->render('contact', ['model' => $model]);
    }

    public function actionBroken()
    {
        $url = Url::to(['site/nowhere']);
        return $this->render('missing-view', ['url' => $url]);
    }
}
