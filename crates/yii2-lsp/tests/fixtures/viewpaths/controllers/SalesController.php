<?php

namespace app\controllers;

use app\components\SalesLayoutRedesignService;
use yii\web\Controller;

class SalesController extends Controller
{
	public function getViewPath()
	{
		$viewPath = parent::getViewPath();
		$layoutService = SalesLayoutRedesignService::getInstance();
		if ($layoutService->useRedesignedLayout($this->action)) {
			return $viewPath . '/redesign';
		}
		return $viewPath;
	}

    public function actionIndex()
    {
        return $this->render('index');
    }

    public function actionNew()
    {
        return $this->render('only-new');
    }

    public function actionOld()
    {
        return $this->render('only-old');
    }

    public function actionMissing()
    {
        return $this->render('missing-everywhere');
    }

    public function actionTernary($mobile)
    {
        return $this->render($mobile ? 'index-mobile' : 'index');
    }

    public function actionSwitch($type)
    {
        switch ($type) {
            case 'a':
                $view = 'only-new';
                break;
            default:
                $view = 'only-old';
        }
        return $this->render($view, ['type' => $type]);
    }

    public function actionMatch($size)
    {
        $kind = match ($size) {
            1 => 'small',
            default => 'big',
        };
        return $this->renderPartial('card-' . $kind);
    }

    public function actionNowhere($size)
    {
        $kind = $size > 1 ? 'huge' : 'tiny';
        return $this->render('card-' . $kind);
    }

    public function actionDynamic($model)
    {
        return $this->render($model->viewName ?? 'index');
    }
}
